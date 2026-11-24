package com.smallthingz.centeral.transfer

import android.app.Application
import android.content.ContentProvider
import android.content.ContentValues
import android.content.pm.ProviderInfo
import android.database.Cursor
import android.database.MatrixCursor
import android.net.Uri
import android.os.CancellationSignal
import android.os.Looper
import android.os.ParcelFileDescriptor
import android.provider.OpenableColumns
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.LooperMode
import org.robolectric.shadows.ShadowContentResolver
import java.time.Duration
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, manifest = Config.NONE)
@LooperMode(LooperMode.Mode.PAUSED)
class SharedFileMetadataTest {
    private val uri = Uri.parse("content://share.metadata.fixture/owned")

    @Test
    fun metadataUsesOnlyTwoColumnsOffMainAndClosesItsCursor() {
        val provider = install(Provider())
        provider.name = "\nReport \uD83D\uDCC4.txt\t"
        provider.size = 19L
        val results = mutableListOf<Result<SharedFileDetails>>()
        val request = SharedFileMetadata.query(RuntimeEnvironment.getApplication().contentResolver, uri, { true }) { results += it }
        try {
            awaitUntil { request.isFinished }
            assertEquals(SharedFileDetails("Report \uD83D\uDCC4.txt", 19L), results.single().getOrThrow())
            assertEquals(listOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE), provider.projection)
            assertFalse(provider.queryOnMain)
            assertEquals(1, provider.calls.get())
            assertEquals(1, provider.closed.get())
            assertEquals(0, provider.streams.get())
            assertEquals(0, provider.types.get())
        } finally { request.cancel(); awaitUntil { request.isFinished } }
        var grantCheckOnMain = true
        val denied = SharedFileMetadata.query(RuntimeEnvironment.getApplication().contentResolver, uri, {
            grantCheckOnMain = Looper.myLooper() == Looper.getMainLooper()
            false
        }) { results += it }
        try {
            awaitUntil { denied.isFinished }
            assertFalse(grantCheckOnMain)
            assertEquals("File details are unavailable.", results.last().exceptionOrNull()?.message)
            assertEquals(2, results.size)
            assertEquals(1, provider.calls.get())
            assertEquals(1, provider.closed.get())
        } finally { denied.cancel(); awaitUntil { denied.isFinished } }
    }

    @Test
    fun deadlineReportsOnceAndRetainsAdmissionUntilQueryAndCancellationReturn() {
        val provider = install(Provider(blockQuery = true, blockCancel = true))
        val results = mutableListOf<Result<SharedFileDetails>>()
        val resolver = RuntimeEnvironment.getApplication().contentResolver
        val request = SharedFileMetadata.query(resolver, uri, { true }) { results += it }
        try {
            assertTrue(provider.started.await(3, TimeUnit.SECONDS))
            shadowOf(Looper.getMainLooper()).idleFor(Duration.ofSeconds(5))
            assertEquals("File details are unavailable.", results.single().exceptionOrNull()?.message)
            assertTrue(provider.cancelling.await(3, TimeUnit.SECONDS))
            assertFalse(provider.cancelOnMain)
            assertFalse(request.isFinished)
            assertThrows(IllegalStateException::class.java) { SharedFileMetadata.query(resolver, uri, { true }) { fail("No new admission") } }
            provider.allowQuery.countDown()
            assertTrue(provider.returning.await(3, TimeUnit.SECONDS))
            assertFalse(request.isFinished)
            assertThrows(IllegalStateException::class.java) { SharedFileMetadata.query(resolver, uri, { true }) { fail("Cancellation still owned") } }
            provider.allowCancel.countDown()
            awaitUntil { request.isFinished }
            assertEquals(1, results.size)
            assertEquals(1, provider.calls.get())
            assertEquals(1, provider.closed.get())
        } finally {
            provider.allowQuery.countDown(); provider.allowCancel.countDown()
            request.cancel(); awaitUntil { request.isFinished }
        }
    }

    @Test
    fun explicitCancelSuppressesLateResultAndLaterQueryHasIndependentBoundedName() {
        val provider = install(Provider(blockQuery = true))
        val resolver = RuntimeEnvironment.getApplication().contentResolver
        val results = mutableListOf<Result<SharedFileDetails>>()
        val request = SharedFileMetadata.query(resolver, uri, { true }) { results += it }
        try {
            assertTrue(provider.started.await(3, TimeUnit.SECONDS))
            request.cancel(); request.cancel()
            assertTrue(provider.cancelling.await(3, TimeUnit.SECONDS))
            assertFalse(provider.cancelOnMain)
            assertThrows(IllegalStateException::class.java) { SharedFileMetadata.query(resolver, uri, { true }) { fail("Query still owned") } }
        } finally {
            provider.allowQuery.countDown(); provider.allowCancel.countDown()
            request.cancel(); awaitUntil { request.isFinished }
        }
        assertTrue(results.isEmpty())
        provider.name = "\uD83D\uDCC4".repeat(1025)
        provider.size = -1L
        val next = SharedFileMetadata.query(resolver, uri, { true }) { results += it }
        try {
            awaitUntil { next.isFinished }
            val details = results.single().getOrThrow()
            assertEquals(1025, details.displayName!!.codePointCount(0, details.displayName.length))
            assertEquals("\uD83D\uDCC4".repeat(1024) + "\u2026", details.displayName)
            assertNull(details.sizeBytes)
            assertEquals(0, provider.streams.get())
        } finally { next.cancel(); awaitUntil { next.isFinished } }
    }

    private fun install(provider: Provider): Provider {
        provider.attachInfo(RuntimeEnvironment.getApplication(), ProviderInfo().apply { authority = uri.authority })
        ShadowContentResolver.registerProviderInternal(uri.authority!!, provider)
        return provider
    }

    private fun awaitUntil(condition: () -> Boolean) {
        val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5)
        while (!condition() && System.nanoTime() < deadline) {
            shadowOf(Looper.getMainLooper()).idle()
            Thread.sleep(1)
        }
        assertTrue("Owned metadata work did not finish", condition())
    }

    private class Provider(blockQuery: Boolean = false, blockCancel: Boolean = false) : ContentProvider() {
        val calls = AtomicInteger()
        val closed = AtomicInteger()
        val streams = AtomicInteger()
        val types = AtomicInteger()
        val started = CountDownLatch(1)
        val returning = CountDownLatch(1)
        val cancelling = CountDownLatch(1)
        val allowQuery = CountDownLatch(if (blockQuery) 1 else 0)
        val allowCancel = CountDownLatch(if (blockCancel) 1 else 0)
        @Volatile var name = "owned.txt"
        @Volatile var size = 7L
        @Volatile var projection = emptyList<String>()
        @Volatile var queryOnMain = false
        @Volatile var cancelOnMain = false
        override fun onCreate() = true
        override fun query(uri: Uri, projection: Array<out String>?, selection: String?, selectionArgs: Array<out String>?, sortOrder: String?): Cursor =
            query(uri, projection, selection, selectionArgs, sortOrder, null)
        override fun query(uri: Uri, projection: Array<out String>?, selection: String?, selectionArgs: Array<out String>?, sortOrder: String?, cancellationSignal: CancellationSignal?): Cursor {
            calls.incrementAndGet()
            this.projection = projection?.toList().orEmpty()
            queryOnMain = Looper.myLooper() == Looper.getMainLooper()
            cancellationSignal?.setOnCancelListener {
                cancelOnMain = Looper.myLooper() == Looper.getMainLooper()
                cancelling.countDown()
                check(allowCancel.await(5, TimeUnit.SECONDS))
            }
            started.countDown()
            check(allowQuery.await(5, TimeUnit.SECONDS))
            val result = object : MatrixCursor(arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE)) {
                override fun close() { super.close(); closed.incrementAndGet() }
            }.apply { addRow(arrayOf<Any?>(name, size)) }
            returning.countDown()
            return result
        }
        override fun openFile(uri: Uri, mode: String): ParcelFileDescriptor { streams.incrementAndGet(); error("No stream permitted") }
        override fun getType(uri: Uri): String? { types.incrementAndGet(); return null }
        override fun insert(uri: Uri, values: ContentValues?): Uri? = error("No insert permitted")
        override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?): Int = error("No delete permitted")
        override fun update(uri: Uri, values: ContentValues?, selection: String?, selectionArgs: Array<out String>?): Int = error("No update permitted")
    }
}
