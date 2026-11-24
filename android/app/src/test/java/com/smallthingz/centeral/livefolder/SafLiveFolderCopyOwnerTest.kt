package com.smallthingz.centeral.livefolder

import android.app.Application
import android.content.ContentProvider
import android.content.ContentValues
import android.content.Intent
import android.content.pm.ProviderInfo
import android.database.Cursor
import android.database.MatrixCursor
import android.net.Uri
import android.os.CancellationSignal
import android.os.ParcelFileDescriptor
import android.provider.DocumentsContract
import com.smallthingz.centeral.managedsync.ManagedSafRoots
import java.io.File
import java.security.MessageDigest
import java.util.concurrent.Callable
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import org.robolectric.shadows.ShadowContentResolver

/** Actual owned ContentResolver/cursors/PFD/Os.read paths with a synthetic provider and
 * Robolectric READ grant. Native admission, physical SAF and remote output remain separate. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, manifest = Config.NONE,
    shadows = [OwnedSafDescriptorShadowLinux::class, OwnedSafDescriptorShadowPfd::class,
        OwnedSafDescriptorShadowResolverPfd::class])
class SafLiveFolderCopyOwnerTest {
    @Test fun descriptorStaysOpenAcrossSequentialReadsAndClosesBeforeVerifiedCompletion() = fixture { f ->
        val before = f.grants()
        val descriptor = f.open()
        assertEquals(5L, descriptor.size)
        val first = f.run(SafLiveFolderOperation.ReadCopy(descriptor.token, 0, 2)) as SafCopyResult.Bytes
        val second = f.run(SafLiveFolderOperation.ReadCopy(descriptor.token, 2, 3)) as SafCopyResult.Bytes
        assertArrayEquals(byteArrayOf(1, 2), first.data);assertArrayEquals(byteArrayOf(3, 4, 5), second.data)
        assertTrue(f.provider.descriptors.single().fileDescriptor.valid())
        val completed = (f.run(SafLiveFolderOperation.FinishCopy(descriptor.token)) as SafCopyResult.Completed).completion
        assertEquals(descriptor.token, completed.token);assertEquals(descriptor.version, completed.version)
        assertEquals(5L, completed.size);assertTrue(completed.eof)
        assertEquals(sha(byteArrayOf(1, 2, 3, 4, 5)), completed.sha256)
        assertFalse(f.provider.descriptors.single().fileDescriptor.valid())
        assertEquals(SafCopyResult.Completed(completed), f.run(SafLiveFolderOperation.FinishCopy(descriptor.token)))
        assertEquals(SafCopyResult.Closed(descriptor.token), f.run(SafLiveFolderOperation.CloseCopy(descriptor.token)))
        assertEquals(listOf("r"), f.provider.modes.toList());assertEquals(before, f.grants())
    }
    @Test fun zeroLengthCopyStillUsesActualDescriptorAndEofProbe() = fixture { f ->
        f.provider.file.writeBytes(byteArrayOf());f.provider.declaredSize = 0
        val descriptor = f.open()
        val done = (f.run(SafLiveFolderOperation.FinishCopy(descriptor.token)) as SafCopyResult.Completed).completion
        assertEquals(0L, done.size);assertEquals(sha(byteArrayOf()), done.sha256);assertTrue(done.eof)
        assertEquals(1, f.provider.descriptors.size)
        assertFalse(f.provider.descriptors.single().fileDescriptor.valid())
    }
    @Test fun knownMetadataEndDoesNotReplaceActualPipeEofProbe() = fixture { f ->
        f.provider.pipeBytes = byteArrayOf(1, 2, 3, 4, 5, 6)
        val descriptor = f.open()
        assertTrue(f.run(SafLiveFolderOperation.ReadCopy(descriptor.token, 0, 5)) is SafCopyResult.Bytes)
        assertEquals(SafCopyResult.Failed(SafLiveFolderProblem.Changed), f.run(SafLiveFolderOperation.FinishCopy(descriptor.token)))
        assertFalse(f.provider.descriptors.single().fileDescriptor.valid())
    }
    @Test fun prematurePipeEofWithholdsShortSuccessfulCopy() = fixture { f ->
        f.provider.pipeBytes = byteArrayOf(1, 2, 3)
        val descriptor = f.open()
        assertEquals(SafCopyResult.Failed(SafLiveFolderProblem.Changed), f.run(SafLiveFolderOperation.ReadCopy(descriptor.token, 0, 5)))
        assertFalse(f.provider.descriptors.single().fileDescriptor.valid())
    }
    @Test fun nullSizeIsUnsupportedBeforeDescriptorOpen() = fixture { f ->
        f.provider.declaredSize = null
        val item = f.item()
        assertEquals(SafCopyResult.Failed(SafLiveFolderProblem.UnsupportedRange), f.run(SafLiveFolderOperation.OpenCopy(item)))
        assertTrue(f.provider.descriptors.isEmpty())
    }
    @Test fun changedMetadataAndRevokedReadCloseTheActualRetainedDescriptor() {
        fixture { f ->
            val descriptor = f.open();f.provider.modified = 2L
            assertEquals(SafCopyResult.Failed(SafLiveFolderProblem.Changed), f.run(SafLiveFolderOperation.ReadCopy(descriptor.token, 0, 5)))
            assertFalse(f.provider.descriptors.single().fileDescriptor.valid())
        }
        fixture { f ->
            val descriptor = f.open();f.app.contentResolver.persistedUriPermissions.clear()
            assertEquals(SafCopyResult.Failed(SafLiveFolderProblem.AuthorityLost), f.run(SafLiveFolderOperation.ReadCopy(descriptor.token, 0, 5)))
            assertFalse(f.provider.descriptors.single().fileDescriptor.valid())
        }
    }
    @Test fun repeatedOrNonSequentialRangeDoesNotReuseMovedDescriptorPosition() = fixture { f ->
        val descriptor = f.open()
        assertTrue(f.run(SafLiveFolderOperation.ReadCopy(descriptor.token, 0, 2)) is SafCopyResult.Bytes)
        assertEquals(SafCopyResult.Failed(SafLiveFolderProblem.UnsupportedRange), f.run(SafLiveFolderOperation.ReadCopy(descriptor.token, 0, 2)))
        assertFalse(f.provider.descriptors.single().fileDescriptor.valid())
    }
    @Test fun idleStopOwnsAndJoinsDescriptorCleanup() = fixture { f ->
        f.open()
        assertFalse(f.copy.isStoppedAndJoined())
        val cleanup = checkNotNull(f.copy.stop())
        assertTrue(f.offMain { cleanup.awaitJoined(5_000) })
        assertTrue(f.copy.isStoppedAndJoined())
        assertFalse(f.provider.descriptors.single().fileDescriptor.valid())
        assertThrows(IllegalStateException::class.java) { f.copy.start(f.permit, SafLiveFolderOperation.OpenCopy("not-used")) }
    }
    @Test fun blockedProviderKeepsWorkerAndLateDescriptorOwnedThroughStop() = fixture { f ->
        val item = f.item();f.provider.blockOpen = true
        val request = f.copy.start(f.permit, SafLiveFolderOperation.OpenCopy(item))
        assertTrue(f.provider.openEntered.await(5, TimeUnit.SECONDS))
        assertSame(request, f.copy.stop())
        assertFalse(f.offMain { request.awaitJoined(20) });assertFalse(f.copy.isStoppedAndJoined())
        assertThrows(IllegalStateException::class.java) { request.result() }
        f.provider.allowOpen.countDown()
        assertTrue(f.offMain { request.awaitJoined(5_000) })
        assertEquals(SafCopyResult.Failed(SafLiveFolderProblem.Cancelled), request.result())
        assertTrue(f.copy.isStoppedAndJoined())
        assertTrue(f.provider.descriptors.all { !it.fileDescriptor.valid() })
    }

    private class Fixture : AutoCloseable {
        val app: Application = RuntimeEnvironment.getApplication()
        val provider = Provider()
        val permit = object : SafLiveFolderPermit {}
        private val executor = Executors.newSingleThreadExecutor()
        private var ownedAdapter: SafLiveFolderAdapter? = null
        private var ownedCopy: SafLiveFolderCopyOwner? = null
        val adapter get() = checkNotNull(ownedAdapter)
        val copy get() = checkNotNull(ownedCopy)
        init {
            try {
                app.contentResolver.persistedUriPermissions.clear()
                provider.attachInfo(app, ProviderInfo().apply { authority = AUTHORITY })
                ShadowContentResolver.registerProviderInternal(AUTHORITY, provider)
                app.contentResolver.takePersistableUriPermission(TREE, Intent.FLAG_GRANT_READ_URI_PERMISSION)
                val observed = offMain { ManagedSafRoots(app).validateReadOnly(TREE, emptyList()) }
                ownedAdapter = SafLiveFolderAdapter(app, object : SafLiveFolderLease {
                    override val root = observed
                    override fun requireCurrent(permit: SafLiveFolderPermit, operation: SafLiveFolderOperation) {
                        if (permit !== this@Fixture.permit) throw SecurityException("Original test permit changed")
                    }
                })
                ownedCopy = SafLiveFolderCopyOwner(adapter)
            } catch (failure: Throwable) { cleanup(failure);throw failure }
        }
        fun <T> offMain(block: () -> T): T = executor.submit(Callable(block)).get(10, TimeUnit.SECONDS)
        fun item(): String {
            val request = adapter.start(permit, SafLiveFolderOperation.ListDirectory(adapter.rootHandle))
            check(offMain { request.awaitJoined(5_000) })
            return (request.result() as SafLiveFolderResult.Directory).entries.single().handle
        }
        fun open(): SafCopyDescriptor {
            val outcome = run(SafLiveFolderOperation.OpenCopy(item()))
            assertTrue("Copy must open the provider descriptor; received $outcome", outcome is SafCopyResult.Opened)
            return (outcome as SafCopyResult.Opened).descriptor
        }
        fun run(operation: SafLiveFolderOperation): SafCopyResult {
            val request = copy.start(permit, operation)
            check(offMain { request.awaitJoined(5_000) })
            return request.result()
        }
        fun grants() = app.contentResolver.persistedUriPermissions.map { Triple(it.uri, it.isReadPermission, it.isWritePermission) }
        override fun close() { cleanup(null)?.let { throw it } }
        private fun cleanup(original: Throwable?): Throwable? {
            var failure = original
            fun record(problem: Throwable) { if (failure == null) failure = problem else if (failure !== problem) failure!!.addSuppressed(problem) }
            provider.allowOpen.countDown()
            var joined = false
            try {
                ownedCopy?.stop()?.let { check(offMain { it.awaitJoined(5_000) }) }
                check(ownedCopy?.isStoppedAndJoined() != false)
                ownedAdapter?.stop()?.let { check(offMain { it.awaitJoined(5_000) }) }
                joined = true
            } catch (problem: Throwable) { record(problem) }
            executor.shutdown()
            var executorJoined = false
            try { executorJoined = executor.awaitTermination(5, TimeUnit.SECONDS);check(executorJoined) }
            catch (problem: Throwable) { record(problem) }
            if (joined && executorJoined) {
                try {
                    check(provider.cursors.all { it.isClosed })
                    check(provider.descriptors.all { !it.fileDescriptor.valid() })
                    provider.deleteOwnedFile();app.contentResolver.persistedUriPermissions.clear()
                } catch (problem: Throwable) { record(problem) }
            }
            try { check(provider.mutations == 0) } catch (problem: Throwable) { record(problem) }
            return failure
        }
    }
    private inline fun fixture(block: (Fixture) -> Unit) { Fixture().use(block) }
    private class Provider : ContentProvider() {
        val cursors = CopyOnWriteArrayList<Cursor>()
        val descriptors = CopyOnWriteArrayList<ParcelFileDescriptor>()
        val modes = CopyOnWriteArrayList<String>()
        val openEntered = CountDownLatch(1)
        val allowOpen = CountDownLatch(1)
        var mutations = 0
        var declaredSize: Long? = 5
        var modified = 1L
        var pipeBytes: ByteArray? = null
        var blockOpen = false
        lateinit var file: File
        override fun onCreate(): Boolean {
            file = File.createTempFile("live-copy-owned", ".bin", requireNotNull(context).cacheDir)
            file.writeBytes(byteArrayOf(1, 2, 3, 4, 5));return true
        }
        fun deleteOwnedFile() { if (this::file.isInitialized) check(file.delete() || !file.exists()) }
        override fun getType(uri: Uri) = "application/octet-stream"
        override fun query(uri: Uri, projection: Array<out String>?, selection: String?, selectionArgs: Array<out String>?, sortOrder: String?): Cursor {
            require(uri.authority == AUTHORITY && DocumentsContract.getTreeDocumentId(uri) == ROOT_ID)
            val child = uri.pathSegments.last() == "children"
            val id = if (child) FILE_ID else DocumentsContract.getDocumentId(uri)
            val columns = requireNotNull(projection)
            return MatrixCursor(columns).also { cursor ->
                cursor.addRow(columns.map { column -> when (column) {
                    DocumentsContract.Document.COLUMN_DOCUMENT_ID -> id
                    DocumentsContract.Document.COLUMN_DISPLAY_NAME -> if (id == ROOT_ID) "Owned root" else "sample.bin"
                    DocumentsContract.Document.COLUMN_MIME_TYPE -> if (id == ROOT_ID) DocumentsContract.Document.MIME_TYPE_DIR else "application/octet-stream"
                    DocumentsContract.Document.COLUMN_SIZE -> if (id == ROOT_ID) null else declaredSize
                    DocumentsContract.Document.COLUMN_LAST_MODIFIED -> modified
                    DocumentsContract.Document.COLUMN_FLAGS -> 0L
                    else -> error("Unexpected projection")
                } }.toTypedArray<Any?>())
                cursors += cursor
            }
        }
        override fun openFile(uri: Uri, mode: String): ParcelFileDescriptor = openFile(uri, mode, null)
        override fun openFile(uri: Uri, mode: String, signal: CancellationSignal?): ParcelFileDescriptor {
            require(mode == "r" && DocumentsContract.getDocumentId(uri) == FILE_ID)
            modes += mode;openEntered.countDown()
            if (blockOpen) check(allowOpen.await(8, TimeUnit.SECONDS))
            val payload = pipeBytes
            val descriptor = if (payload == null) OwnedSafDescriptorIo.open(file) else {
                // Actual owned bytes and EOF, with explicit nonseekable fixture semantics;
                // this is not an Android kernel-pipe or reliable-error protocol qualification.
                file.writeBytes(payload)
                OwnedSafDescriptorIo.open(file, seekable = false)
            }
            descriptors += descriptor;return descriptor
        }
        override fun insert(uri: Uri, values: ContentValues?): Uri? { mutations++;error("No writes") }
        override fun update(uri: Uri, values: ContentValues?, selection: String?, selectionArgs: Array<out String>?): Int { mutations++;error("No writes") }
        override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?): Int { mutations++;error("No writes") }
    }
    companion object {
        private const val AUTHORITY = "com.smallthingz.centeral.livefolder.copytest"
        private const val ROOT_ID = "root"
        private const val FILE_ID = "sample"
        private val TREE = DocumentsContract.buildTreeDocumentUri(AUTHORITY, ROOT_ID)
        private fun sha(bytes: ByteArray) = MessageDigest.getInstance("SHA-256").digest(bytes)
            .joinToString("") { "%02x".format(it.toInt() and 255) }
    }
}
