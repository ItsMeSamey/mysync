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
    @Test fun readOnlyResolverListsOpaqueHandlesAndReadsActualSeekedBytes() = fixture { f ->
        val before = f.grants()
        val listed = f.run(SafLiveFolderOperation.ListDirectory(f.adapter.rootHandle)) as SafLiveFolderResult.Directory
        assertEquals(1, listed.entries.size)
        val file = listed.entries.single()
        assertEquals("sample.bin", file.name)
        assertFalse(file.handle.contains("content:"))
        assertNotEquals(FILE_ID, file.handle)
        val result = f.run(SafLiveFolderOperation.Read(file.handle, 2, 16)) as SafLiveFolderResult.Bytes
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

    @Test fun cursorLoadingErrorsDuplicatesAndInvalidMetadataNeverYieldPartialDirectory() {
        val variants: List<(Provider) -> Unit> = listOf(
            { it.loading = true }, { it.providerError = true }, { it.lateLoading = true },
            { it.duplicates = true }, { it.cycle = true }, { it.throwAfterFirst = true },
            { it.childName = "é".repeat(128) }, { it.childName = "bad\nname" },
        )
        for (configure in variants) fixture { f ->
            configure(f.provider)
            assertTrue(f.run(SafLiveFolderOperation.ListDirectory(f.adapter.rootHandle)) is SafLiveFolderResult.Failed)
            assertTrue(f.provider.cursors.all { it.isClosed })
            assertTrue(f.provider.modes.isEmpty())
        }
    }

    @Test fun partialCloudDirectoryIsPendingUntilACompleteFreshQuery() = fixture { f ->
        f.provider.extraRows = 40
        f.provider.loading = true
        assertEquals(SafLiveFolderResult.Failed(SafLiveFolderProblem.DirectoryPending),
            f.run(SafLiveFolderOperation.ListDirectory(f.adapter.rootHandle)))
        f.provider.loading = false
        f.provider.lateLoading = true
        assertEquals(SafLiveFolderResult.Failed(SafLiveFolderProblem.DirectoryPending),
            f.run(SafLiveFolderOperation.ListDirectory(f.adapter.rootHandle)))
        assertTrue(f.provider.cursors.all { it.isClosed })
        f.provider.lateLoading = false
        val complete = f.run(SafLiveFolderOperation.ListDirectory(f.adapter.rootHandle)) as SafLiveFolderResult.Directory
        assertEquals(32, complete.entries.size)
        val rest = f.run(SafLiveFolderOperation.ListDirectory(f.adapter.rootHandle, cursor = complete.nextCursor)) as SafLiveFolderResult.Directory
        assertEquals(9, rest.entries.size)
        assertNull(rest.nextCursor)
        assertEquals(3, f.provider.childQueries)
        assertTrue(f.provider.cursors.all { it.isClosed })
    }

    @Test fun navigationAwayCancelsLatePartialOwnershipWithoutPublishingAListing() = fixture { f ->
        f.provider.loading = true
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
        f.provider.afterChildren = { entered.countDown();check(release.await(5,TimeUnit.SECONDS)) }
        val request = f.adapter.start(f.permit,SafLiveFolderOperation.ListDirectory(f.adapter.rootHandle))
        try {
            assertTrue(entered.await(5,TimeUnit.SECONDS))
            request.cancel()
            assertFalse(f.offMain {request.awaitJoined(20)})
            assertThrows(IllegalStateException::class.java) {request.result()}
        } finally { release.countDown() }
        assertTrue(f.offMain {request.awaitJoined(5_000)})
        assertEquals(SafLiveFolderResult.Failed(SafLiveFolderProblem.Cancelled),request.result())
        f.provider.loading=false
        f.provider.afterChildren=null
        val complete=f.run(SafLiveFolderOperation.ListDirectory(f.adapter.rootHandle)) as SafLiveFolderResult.Directory
        assertEquals(1,complete.entries.size)
        assertNull(complete.nextCursor)
        assertTrue(f.provider.cursors.all { it.isClosed })
    }

    @Test fun ordinaryLargeDirectoryUsesOneListingAndPagesPastOldHandleLimit() = fixture { f ->
        f.provider.extraRows = 130
        val entries = mutableListOf<SafLiveFolderEntry>()
        val first = f.run(SafLiveFolderOperation.ListDirectory(f.adapter.rootHandle)) as SafLiveFolderResult.Directory
        assertEquals(32, first.entries.size)
        assertNotNull(first.nextCursor)
        entries += first.entries
        var token = first.nextCursor
        while (token != null) {
            val page = f.run(SafLiveFolderOperation.ListDirectory(f.adapter.rootHandle, cursor = token)) as SafLiveFolderResult.Directory
            assertTrue(page.entries.size in 1..32)
            val repeated = f.run(SafLiveFolderOperation.ListDirectory(f.adapter.rootHandle, cursor = token))
            assertEquals(page, repeated)
            entries += page.entries
            token = page.nextCursor
        }
        assertEquals(131, entries.size)
        assertEquals(131, entries.map { it.handle }.toSet().size)
        assertEquals(1, f.provider.childQueries)
        assertEquals(entries.last(), (f.run(SafLiveFolderOperation.Stat(entries.last().handle)) as SafLiveFolderResult.Metadata).entry)
        assertTrue(f.provider.cursors.all { it.isClosed })
    }

    @Test fun tenThousandEntriesHaveARealFirstPageAndClosedProviderCursor() = fixture { f ->
        f.provider.extraRows = 10_000
        val runtime = Runtime.getRuntime()
        val usedBefore = runtime.totalMemory() - runtime.freeMemory()
        val started = System.nanoTime()
        val first = f.run(SafLiveFolderOperation.ListDirectory(f.adapter.rootHandle)) as SafLiveFolderResult.Directory
        val elapsed = (System.nanoTime() - started) / 1_000_000
        val usedAfter = runtime.totalMemory() - runtime.freeMemory()
        println("Owned 10001-row provider: first page ${elapsed}ms, JVM used delta ${usedAfter - usedBefore} bytes (not device RSS)")
        assertEquals(32, first.entries.size)
        assertNotNull(first.nextCursor)
        assertEquals(1, f.provider.childQueries)
        assertTrue(f.provider.cursors.all { it.isClosed })
        val next = f.run(SafLiveFolderOperation.ListDirectory(f.adapter.rootHandle, cursor = first.nextCursor)) as SafLiveFolderResult.Directory
        assertEquals(32, next.entries.size)
        assertEquals(1, f.provider.childQueries)
        assertTrue(f.provider.cursors.all { it.isClosed })
    }

    @Test fun nestedContinuationDoesNotRelistLargeParentAndDisplacedDirectoryFails() = fixture { f ->
        f.provider.nestedPresent = true
        f.provider.extraRows = 80
        val root = f.run(SafLiveFolderOperation.ListDirectory(f.adapter.rootHandle)) as SafLiveFolderResult.Directory
        val nested = root.entries.single { it.name == "Nested" }
        val first = f.run(SafLiveFolderOperation.ListDirectory(nested.handle)) as SafLiveFolderResult.Directory
        assertEquals(32, first.entries.size)
        val parentQueries = f.provider.rootChildQueries
        val next = f.run(SafLiveFolderOperation.ListDirectory(nested.handle, cursor = first.nextCursor)) as SafLiveFolderResult.Directory
        assertEquals(32, next.entries.size)
        assertEquals(parentQueries, f.provider.rootChildQueries)
        f.provider.rootModified = 2L
        f.provider.nestedPresent = false
        assertEquals(SafLiveFolderResult.Failed(SafLiveFolderProblem.Changed),
            f.run(SafLiveFolderOperation.ListDirectory(nested.handle, cursor = next.nextCursor)))
        assertEquals(parentQueries + 1, f.provider.rootChildQueries)
        assertTrue(f.provider.cursors.all { it.isClosed })
    }

    @Test fun changedDirectoryCursorFailsAndFreshListingRecoversWithCurrentHandles() = fixture { f ->
        f.provider.extraRows = 40
        val first = f.run(SafLiveFolderOperation.ListDirectory(f.adapter.rootHandle)) as SafLiveFolderResult.Directory
        val token = checkNotNull(first.nextCursor)
        f.provider.modified = 2L
        assertEquals(SafLiveFolderResult.Failed(SafLiveFolderProblem.Changed),
            f.run(SafLiveFolderOperation.ListDirectory(f.adapter.rootHandle, cursor = token)))
        val refreshed = f.run(SafLiveFolderOperation.ListDirectory(f.adapter.rootHandle)) as SafLiveFolderResult.Directory
        assertNotEquals(first.entries.first().handle, refreshed.entries.first().handle)
        assertEquals(SafLiveFolderResult.Failed(SafLiveFolderProblem.UnknownHandle),
            f.run(SafLiveFolderOperation.ListDirectory(f.adapter.rootHandle, cursor = token)))
        assertTrue(f.run(SafLiveFolderOperation.ListDirectory(f.adapter.rootHandle, cursor = refreshed.nextCursor)) is SafLiveFolderResult.Directory)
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
        val result = f.run(SafLiveFolderOperation.Read(item.handle, 0, 8)) as SafLiveFolderResult.Bytes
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
        var extraRows = 0
        var childQueries = 0
        var rootChildQueries = 0
        var nestedPresent = false
        var rootModified: Long? = null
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
                    DocumentsContract.Document.COLUMN_MIME_TYPE -> if (id == ROOT_ID || id == "nested-dir") DocumentsContract.Document.MIME_TYPE_DIR else "application/octet-stream"
                    DocumentsContract.Document.COLUMN_SIZE -> if (id == ROOT_ID || id == "nested-dir") null else 5L
                    DocumentsContract.Document.COLUMN_LAST_MODIFIED -> if (id == ROOT_ID) rootModified ?: modified else modified
                    DocumentsContract.Document.COLUMN_FLAGS -> 0L
                    else -> error("Unexpected projection")
                } }.toTypedArray<Any?>())
            }
            if (children) {
                childQueries++
                if (parent == ROOT_ID) { rootChildQueries++; if (nestedPresent) row("nested-dir","Nested") }
                if (!absent) row(if (cycle) ROOT_ID else FILE_ID, childName)
                if (duplicates) row(FILE_ID, "sample.bin")
                if (throwAfterFirst) row("second", "second.bin")
                repeat(extraRows) { row("extra-$it", "extra-$it") }
                afterChildren?.invoke()
            } else row(parent, when(parent) { ROOT_ID -> "Owned root"; "nested-dir" -> "Nested"; else -> "sample.bin" })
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
        private val TREE get() = DocumentsContract.buildTreeDocumentUri(AUTHORITY, ROOT_ID)
    }
}
