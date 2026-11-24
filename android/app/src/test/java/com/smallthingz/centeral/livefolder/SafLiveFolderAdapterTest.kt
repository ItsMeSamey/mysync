package com.smallthingz.centeral.livefolder

import android.app.Application
import android.content.ContentProvider
import android.content.ContentValues
import android.content.Intent
import android.content.pm.ProviderInfo
import android.database.Cursor
import android.database.MatrixCursor
import android.net.Uri
import android.os.Bundle
import android.os.CancellationSignal
import android.os.ParcelFileDescriptor
import android.provider.DocumentsContract
import android.system.Os
import android.system.OsConstants
import com.smallthingz.centeral.managedsync.ManagedSafRoots
import java.io.File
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

/** Real resolver/cursors/PFDs, an owned synthetic provider and Robolectric-only grant objects.
 * These cases do not establish Binder grants, a physical picker, Foundation output or UI wiring. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, manifest = Config.NONE,
    shadows = [OwnedSafDescriptorShadowLinux::class, OwnedSafDescriptorShadowPfd::class,
        OwnedSafDescriptorShadowResolverPfd::class])
class SafLiveFolderAdapterTest {
    @Test fun resolverDescriptorBridgePreservesActualSeekReadEofAndClose() = fixture { f ->
        f.offMain {
            val uri = DocumentsContract.buildDocumentUriUsingTree(TREE, FILE_ID)
            val descriptor = checkNotNull(f.app.contentResolver.openFileDescriptor(uri, "r"))
            descriptor.use {
                val fd = descriptor.fileDescriptor
                assertTrue("Resolver must expose a live provider descriptor", fd.valid())
                assertSame("Resolver wrapping must retain the registered descriptor",
                    f.provider.descriptors.single().fileDescriptor, fd)
                assertEquals(5L, descriptor.statSize)
                assertEquals(2L, Os.lseek(fd, 2, OsConstants.SEEK_SET))
                val bytes = ByteArray(8)
                assertEquals(3, Os.read(fd, bytes, 0, bytes.size))
                assertArrayEquals(byteArrayOf(3, 4, 5), bytes.copyOf(3))
                assertEquals("EOF must come from an actual descriptor read", 0,
                    Os.read(fd, bytes, 0, bytes.size))
                descriptor.checkError()
            }
            assertFalse("Closing the resolver owner must close the provider descriptor",
                f.provider.descriptors.single().fileDescriptor.valid())
        }
    }

    @Test fun readOnlyResolverListsOpaqueHandlesAndReadsActualSeekedBytes() = fixture { f ->
        val before = f.grants()
        val listed = f.run(SafLiveFolderOperation.ListDirectory(f.adapter.rootHandle)) as SafLiveFolderResult.Directory
        assertEquals(1, listed.entries.size)
        val file = listed.entries.single()
        assertEquals("sample.bin", file.name)
        assertFalse(file.handle.contains("content:"))
        assertNotEquals(FILE_ID, file.handle)
        val outcome = f.run(SafLiveFolderOperation.Read(file.handle, 2, 16))
        assertTrue("Seeked read must return Bytes; received $outcome", outcome is SafLiveFolderResult.Bytes)
        val result = outcome as SafLiveFolderResult.Bytes
        assertArrayEquals(byteArrayOf(3, 4, 5), result.data)
        assertTrue(result.eof)
        assertNull(result.failure)
        assertEquals("2848698aa4b3431e3db06c343ca2cb0455f8aaf16c85cdd828c92ddf7dc134f8", result.sha256)
        assertEquals(listOf("r"), f.provider.modes.toList())
        assertEquals(before, f.grants())
        assertEquals(0, f.provider.mutations)
        assertTrue(f.provider.cursors.all { it.isClosed })
        assertTrue(f.provider.descriptors.all { !it.fileDescriptor.valid() })
    }

    @Test fun cursorLoadingErrorsDuplicatesAndBoundedOverflowNeverYieldPartialDirectory() {
        val variants: List<(Provider) -> Unit> = listOf(
            { it.loading = true }, { it.providerError = true }, { it.lateLoading = true },
            { it.duplicates = true }, { it.cycle = true }, { it.overflow = true }, { it.throwAfterFirst = true },
            { it.childName = "é".repeat(128) }, { it.childName = "bad\nname" },
        )
        for (configure in variants) fixture { f ->
            configure(f.provider)
            assertTrue(f.run(SafLiveFolderOperation.ListDirectory(f.adapter.rootHandle)) is SafLiveFolderResult.Failed)
            assertTrue(f.provider.cursors.all { it.isClosed })
            assertTrue(f.provider.modes.isEmpty())
        }
    }

    @Test fun revokedReadOrWithdrawnOriginalPermitWithholdsActualIoResult() {
        fixture { f ->
            val item = (f.run(SafLiveFolderOperation.ListDirectory(f.adapter.rootHandle)) as SafLiveFolderResult.Directory).entries.single()
            f.app.contentResolver.persistedUriPermissions.clear() // In-memory Robolectric grant only.
            assertEquals(SafLiveFolderResult.Failed(SafLiveFolderProblem.AuthorityLost), f.run(SafLiveFolderOperation.Read(item.handle, 0, 8)))
            assertTrue(f.provider.modes.isEmpty())
        }
        fixture { f ->
            f.provider.afterChildren = { f.current = false }
            assertEquals(SafLiveFolderResult.Failed(SafLiveFolderProblem.AuthorityLost), f.run(SafLiveFolderOperation.ListDirectory(f.adapter.rootHandle)))
            assertTrue(f.provider.cursors.all { it.isClosed })
        }
    }

    @Test fun changedMembershipAndMetadataAreNotOldOpaqueHandleAuthority() = fixture { f ->
        val item = (f.run(SafLiveFolderOperation.ListDirectory(f.adapter.rootHandle)) as SafLiveFolderResult.Directory).entries.single()
        f.provider.absent = true
        assertEquals(SafLiveFolderResult.Failed(SafLiveFolderProblem.Changed), f.run(SafLiveFolderOperation.Stat(item.handle)))
        f.provider.absent = false
        f.provider.modified = 2L
        assertEquals(SafLiveFolderResult.Failed(SafLiveFolderProblem.Changed), f.run(SafLiveFolderOperation.Read(item.handle, 0, 8)))
        assertTrue(f.provider.modes.isEmpty())
    }

    @Test fun reliablePipePartialFailureDoesNotBecomeEofOrCompleteRange() = fixture { f ->
        val item = (f.run(SafLiveFolderOperation.ListDirectory(f.adapter.rootHandle)) as SafLiveFolderResult.Directory).entries.single()
        f.provider.pipeError = true
        val outcome = f.run(SafLiveFolderOperation.Read(item.handle, 0, 8))
        assertTrue("Partial pipe read must return Bytes; received $outcome", outcome is SafLiveFolderResult.Bytes)
        val result = outcome as SafLiveFolderResult.Bytes
        assertArrayEquals(byteArrayOf(1, 2, 3), result.data)
        assertFalse(result.eof)
        assertEquals(SafLiveFolderProblem.ProviderFailure, result.failure)
        assertEquals(3, result.data.size)
    }

    @Test fun nonSeekableOffsetIsUnsupportedWithoutDiscardingUnboundedBytes() = fixture { f ->
        val item = (f.run(SafLiveFolderOperation.ListDirectory(f.adapter.rootHandle)) as SafLiveFolderResult.Directory).entries.single()
        f.provider.pipeError = true
        assertEquals(SafLiveFolderResult.Failed(SafLiveFolderProblem.UnsupportedRange), f.run(SafLiveFolderOperation.Read(item.handle, 1, 8)))
    }

    @Test fun ignoredCancellationRetainsOriginalWorkerUntilRealProviderReturnAndJoin() = fixture { f ->
        val item = (f.run(SafLiveFolderOperation.ListDirectory(f.adapter.rootHandle)) as SafLiveFolderResult.Directory).entries.single()
        f.provider.blockOpen = true
        val request = f.adapter.start(f.permit, SafLiveFolderOperation.Read(item.handle, 0, 8))
        assertTrue(f.provider.openEntered.await(5, TimeUnit.SECONDS))
        request.cancel()
        assertFalse(f.offMain { request.awaitJoined(20) })
        assertThrows(IllegalStateException::class.java) { request.result() }
        assertThrows(IllegalStateException::class.java) { f.adapter.start(f.permit, SafLiveFolderOperation.Stat(f.adapter.rootHandle)) }
        assertSame(request, f.adapter.stop())
        f.provider.allowOpen.countDown()
        assertTrue(f.offMain { request.awaitJoined(5_000) })
        assertEquals(SafLiveFolderResult.Failed(SafLiveFolderProblem.Cancelled), request.result())
        assertTrue(f.provider.descriptors.all { !it.fileDescriptor.valid() })
        // Stop closes admission permanently, including after the last actual worker has joined.
        assertThrows(IllegalStateException::class.java) { f.adapter.start(f.permit, SafLiveFolderOperation.Stat(f.adapter.rootHandle)) }
        assertEquals(1, f.grants().size)
    }

    @Test fun closeFailureDoesNotPretendReservationSettledOrPermitReplacement() {
        val owner = SafLiveFolderIo()
        val request = owner.start { scope ->
            scope.track(java.io.Closeable { throw java.io.IOException("Owned test close failure") })
            SafLiveFolderResult.Failed(SafLiveFolderProblem.ProviderFailure)
        }
        val executor = Executors.newSingleThreadExecutor()
        try {
            assertFalse(executor.submit(Callable { request.awaitJoined(5_000) }).get(6, TimeUnit.SECONDS))
            assertThrows(IllegalStateException::class.java) { request.result() }
            assertThrows(IllegalStateException::class.java) { owner.start { SafLiveFolderResult.Failed(SafLiveFolderProblem.ProviderFailure) } }
        } finally {
            owner.stop()?.let { assertFalse(executor.submit(Callable { it.awaitJoined(5_000) }).get(6, TimeUnit.SECONDS)) }
            executor.shutdown()
            assertTrue(executor.awaitTermination(5, TimeUnit.SECONDS))
        }
    }

    private class Fixture : AutoCloseable {
        val app: Application = RuntimeEnvironment.getApplication()
        val provider = Provider()
        val permit = object : SafLiveFolderPermit {}
        @Volatile var current = true
        private val executor = Executors.newSingleThreadExecutor()
        private var ownedAdapter: SafLiveFolderAdapter? = null
        val adapter: SafLiveFolderAdapter get() = checkNotNull(ownedAdapter)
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
                        if (!current || permit !== this@Fixture.permit) throw SecurityException("Original owned test lease withdrawn")
                    }
                })
            } catch (failure: Throwable) {
                cleanup(failure)
                throw failure
            }
        }
        fun <T> offMain(block: () -> T): T = executor.submit(Callable(block)).get(10, TimeUnit.SECONDS)
        fun run(operation: SafLiveFolderOperation): SafLiveFolderResult {
            val request = adapter.start(permit, operation)
            check(offMain { request.awaitJoined(5_000) })
            return request.result()
        }
        fun grants() = app.contentResolver.persistedUriPermissions.map { Triple(it.uri, it.isReadPermission, it.isWritePermission) }
        override fun close() { cleanup(null)?.let { throw it } }
        private fun cleanup(original: Throwable?): Throwable? {
            var failure = original
            fun record(next: Throwable) {
                if (failure == null) failure = next else if (failure !== next) failure!!.addSuppressed(next)
            }
            var ioJoined = ownedAdapter == null
            var executorJoined = false
            provider.allowOpen.countDown()
            try {
                val pending = ownedAdapter?.stop()
                ioJoined = pending == null || offMain { pending.awaitJoined(5_000) }
                check(ioJoined) { "Actual adapter I/O remains unjoined; retain owned resources" }
            } catch (next: Throwable) { record(next) }
            finally {
                // Always settle the fixture's own validation/join executor, even on assertion failure.
                executor.shutdown()
                try {
                    executorJoined = executor.awaitTermination(5, TimeUnit.SECONDS)
                    check(executorJoined) { "Fixture executor remains live; retain owned resources" }
                } catch (next: Throwable) { record(next) }
                if (ioJoined && executorJoined) {
                    try { provider.deleteOwnedFile() } catch (next: Throwable) { record(next) }
                    try { app.contentResolver.persistedUriPermissions.clear() } catch (next: Throwable) { record(next) }
                }
                try { check(provider.mutations == 0) } catch (next: Throwable) { record(next) }
            }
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
        var loading = false
        var providerError = false
        var lateLoading = false
        var duplicates = false
        var cycle = false
        var overflow = false
        var throwAfterFirst = false
        var absent = false
        var childName = "sample.bin"
        var modified = 1L
        var afterChildren: (() -> Unit)? = null
        var pipeError = false
        var blockOpen = false
        lateinit var file: File
        override fun onCreate(): Boolean {
            file = File.createTempFile("live-folder-owned", ".bin", requireNotNull(context).cacheDir)
            file.writeBytes(byteArrayOf(1, 2, 3, 4, 5))
            return true
        }
        fun deleteOwnedFile() { if (this::file.isInitialized) check(file.delete() || !file.exists()) }
        override fun getType(uri: Uri) = "application/octet-stream"
        override fun query(uri: Uri, projection: Array<out String>?, selection: String?, selectionArgs: Array<out String>?, sortOrder: String?): Cursor {
            require(uri.authority == AUTHORITY && DocumentsContract.getTreeDocumentId(uri) == ROOT_ID)
            val children = uri.pathSegments.last() == "children"
            val parent = DocumentsContract.getDocumentId(uri)
            val columns = requireNotNull(projection)
            val cursor = object : MatrixCursor(columns) {
                override fun getExtras(): Bundle = Bundle().apply {
                    if (loading && children || lateLoading && children && isAfterLast) putBoolean(DocumentsContract.EXTRA_LOADING, true)
                    if (providerError && children) putString(DocumentsContract.EXTRA_ERROR, "Owned provider test error")
                }
                override fun onMove(oldPosition: Int, newPosition: Int): Boolean {
                    if (throwAfterFirst && children && oldPosition == 0) throw IllegalStateException("Owned cursor partial failure")
                    return super.onMove(oldPosition, newPosition)
                }
            }
            fun row(id: String, name: String) {
                cursor.addRow(columns.map { column -> when (column) {
                    DocumentsContract.Document.COLUMN_DOCUMENT_ID -> id
                    DocumentsContract.Document.COLUMN_DISPLAY_NAME -> name
                    DocumentsContract.Document.COLUMN_MIME_TYPE -> if (id == ROOT_ID) DocumentsContract.Document.MIME_TYPE_DIR else "application/octet-stream"
                    DocumentsContract.Document.COLUMN_SIZE -> if (id == ROOT_ID) null else 5L
                    DocumentsContract.Document.COLUMN_LAST_MODIFIED -> modified
                    DocumentsContract.Document.COLUMN_FLAGS -> 0L
                    else -> error("Unexpected projection")
                } }.toTypedArray<Any?>())
            }
            if (children) {
                if (!absent) row(if (cycle) ROOT_ID else FILE_ID, childName)
                if (duplicates) row(FILE_ID, "sample.bin")
                if (throwAfterFirst) row("second", "second.bin")
                if (overflow) repeat(33) { row("extra-$it", "extra-$it") }
                afterChildren?.invoke()
            } else row(parent, if (parent == ROOT_ID) "Owned root" else "sample.bin")
            cursors += cursor
            return cursor
        }
        override fun openFile(uri: Uri, mode: String): ParcelFileDescriptor = openFile(uri, mode, null)
        override fun openFile(uri: Uri, mode: String, signal: CancellationSignal?): ParcelFileDescriptor {
            require(mode == "r" && DocumentsContract.getDocumentId(uri) == FILE_ID)
            modes += mode
            openEntered.countDown()
            if (blockOpen) check(allowOpen.await(8, TimeUnit.SECONDS)) // Deliberately ignores CancellationSignal.
            val descriptor = if (pipeError) {
                // The default Robolectric reliable pipe is a regular-file surrogate.
                // Model nonseekability and its error receipt only after real partial bytes/EOF.
                file.writeBytes(byteArrayOf(1, 2, 3))
                OwnedSafDescriptorIo.open(file, seekable = false, errorAtEof = "Owned partial read failure")
            } else OwnedSafDescriptorIo.open(file)
            descriptors += descriptor
            return descriptor
        }
        override fun insert(uri: Uri, values: ContentValues?): Uri? { mutations++; error("No writes") }
        override fun update(uri: Uri, values: ContentValues?, selection: String?, selectionArgs: Array<out String>?): Int { mutations++; error("No writes") }
        override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?): Int { mutations++; error("No writes") }
    }
    companion object {
        private const val AUTHORITY = "com.smallthingz.centeral.livefolder.ownedtest"
        private const val ROOT_ID = "opaque-root"
        private const val FILE_ID = "opaque-file"
        private val TREE = DocumentsContract.buildTreeDocumentUri(AUTHORITY, ROOT_ID)
    }
}
