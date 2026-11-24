package com.smallthingz.centeral.livefolder

import android.app.Activity
import android.app.Application
import android.content.Context
import android.content.ContextWrapper
import android.content.Intent
import android.content.pm.ProviderInfo
import android.content.pm.ResolveInfo
import android.database.Cursor
import android.database.MatrixCursor
import android.net.Uri
import android.os.CancellationSignal
import android.os.ParcelFileDescriptor
import android.provider.DocumentsContract
import android.provider.DocumentsProvider
import com.smallthingz.centeral.transfer.DirectoryChannelShadowBlockGuardOs
import com.smallthingz.centeral.transfer.DirectoryChannelShadowLinux
import java.io.File
import java.util.UUID
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.shadows.ShadowContentResolver

/** Real resolver/file-descriptor IO with an owned DocumentsProvider. The source is a strict typed
 * protocol fixture, not a network/JNI qualification. Resolver permissions are Robolectric state. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, manifest = Config.NONE,
    shadows = [DirectoryChannelShadowLinux::class, DirectoryChannelShadowBlockGuardOs::class])
class SafCopyDestinationTest {
    @Test fun originalResultPersistsOnlyItsOfferedReadWriteModes() {
        for (read in listOf(false, true)) fixture { f ->
            val destination = f.destination()
            val expectedModes = Intent.FLAG_GRANT_WRITE_URI_PERMISSION or
                (if (read) Intent.FLAG_GRANT_READ_URI_PERMISSION else 0)
            val flags = expectedModes or Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION or
                Intent.FLAG_GRANT_PREFIX_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK
            assertTrue(destination.selected(destination.request, Activity.RESULT_OK,
                f.result().setFlags(flags), { true }))
            val grant = f.context.contentResolver.persistedUriPermissions.single { it.uri == f.uri }
            assertEquals(read, grant.isReadPermission)
            assertTrue(grant.isWritePermission)
            assertEquals(expectedModes, destination.snapshot().getInt("modes"))
            assertEquals(flags, destination.snapshot().getInt("result_flags"))
            assertEquals(0, destination.snapshot().getInt("prior_modes"))
            assertEquals(0, f.provider.writes)
        }
        for (flags in listOf(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION,
            Intent.FLAG_GRANT_WRITE_URI_PERMISSION)) fixture { f ->
            val destination = f.destination()
            assertThrows(IllegalArgumentException::class.java) {
                destination.selected(destination.request, Activity.RESULT_OK, f.result().setFlags(flags), { true })
            }
            assertEquals("result_received", destination.snapshot().getString("phase"))
            assertTrue(f.context.contentResolver.persistedUriPermissions.none { it.uri == f.uri })
            assertEquals(0, f.provider.writes)
        }
    }

    @Test fun originalPickerResultIsOnceOnlyAndWrongRequestCannotRetarget() = fixture { f ->
        val destination = f.destination()
        assertEquals(Intent.ACTION_CREATE_DOCUMENT, destination.request.intent().action)
        val wrong = destination.request.copy(binding = destination.binding.copy(operation = "e".repeat(32)))
        assertThrows(IllegalStateException::class.java) { destination.selected(wrong, Activity.RESULT_OK, f.result(), { true }) }
        assertEquals("picker_pending", destination.snapshot().getString("phase"))
        assertTrue(destination.selected(destination.request, Activity.RESULT_OK, f.result(), { true }))
        val snapshot = destination.snapshot().toString()
        assertThrows(IllegalStateException::class.java) { destination.selected(destination.request, Activity.RESULT_OK, f.result(f.other), { true }) }
        assertEquals(snapshot, destination.snapshot().toString())
        assertEquals(0, f.provider.writes)
        assertArrayEquals("original".toByteArray(), f.provider.file.readBytes())
        assertEquals(f.uri.toString(), destination.snapshot().getString("uri"))
        val cancelled = f.destination()
        assertFalse(cancelled.selected(cancelled.request, Activity.RESULT_CANCELED, null, { true }))
        assertEquals("picker_cancelled", cancelled.snapshot().getString("phase"))
        assertThrows(IllegalStateException::class.java) { cancelled.selected(cancelled.request, Activity.RESULT_OK, f.result(), { true }) }
    }

    @Test fun realWriteReadbackJoinAndSourceSettlementAreDistinctAndOnceOnly() = fixture { f ->
        val bytes = ByteArray(600003) { (it % 251).toByte() }
        val destination = f.selected()
        val source = Source(destination.binding, bytes) { acknowledged ->
            val saved = destination.snapshot()
            if (acknowledged > 1) {
                assertTrue(saved.getLong("offset") > 0)
                assertEquals(saved.getLong("offset"), File(destination.directory, "payload").length())
            } else assertEquals("receiving", saved.getString("phase"))
        }
        val worker = f.start(destination, source)
        val joined = requireNotNull(worker.await(5000))
        assertNull(joined.failureClass)
        assertFalse(joined.cancelled)
        assertTrue(joined.joinReceiptDurable)
        assertEquals(0, joined.descriptorCloseDebt)
        assertTrue(requireNotNull(joined.destination).outputClosed)
        assertTrue(joined.destination!!.readbackMatched)
        assertTrue(joined.destination!!.durableProviderStorageUnproven)
        assertArrayEquals(bytes, f.provider.file.readBytes())
        assertEquals(listOf(1L, 2L, 3L, 4L), source.acks)
        assertEquals(1, f.provider.writes)
        assertEquals(1, f.provider.reads)
        assertEquals(0, source.closes)
        assertEquals("worker_joined", destination.snapshot().getString("phase"))
        assertEquals(5, source.lastId)
        assertTrue(worker.settleSource(1000).finishAcknowledged)
        assertEquals(listOf(1L, 2L, 3L, 4L, 5L), source.acks)
        assertEquals(1, source.closes)
        assertTrue(worker.settleSource(1000).closeAcknowledged)
        assertEquals(1, source.closes)
        assertEquals(0, f.provider.deletes)
        val before = destination.snapshot().toString()
        assertEquals(before, SafCopyDestination.inspect(f.context, destination.request).toString())
        assertEquals(before, destination.snapshot().toString())
        val recovery = SafCopyDestination.recover(f.context, destination.request)
        assertTrue(recovery.historicalWorkerJoined && recovery.readbackVerified && recovery.closeAcknowledged)
        assertFalse(recovery.sourceCleanupUnknown)
        f.provider.file.writeText("Later user edit")
        assertEquals(recovery, SafCopyDestination.recover(f.context, destination.request))
        assertEquals("Later user edit", f.provider.file.readText())
        assertEquals(1, f.provider.reads)
        assertThrows(IllegalStateException::class.java) {
            SafCopyDestination.recover(f.context, destination.request.copy(binding = destination.binding.copy(peerDevice = "9".repeat(64))))
        }
        assertThrows(IllegalStateException::class.java) { SafCopyDestination.create(f.context, destination.request) }
    }

    @Test fun digestRangeAndOwnerFailuresDoNotWriteOrAcknowledgeUnconsumedOutput() {
        for (kind in listOf("digest", "range", "owner", "version", "token", "eof")) fixture { f ->
            val destination = f.selected()
            var current = true
            val source = Source(destination.binding, "payload".toByteArray())
            source.badDigest = kind == "digest"
            source.badRange = kind == "range"
            source.badCompletion = kind
            if (kind == "owner") source.beforeRead = { current = false }
            val worker = f.start(destination, source) { current }
            val joined = requireNotNull(worker.await(5000))
            assertNotNull(joined.failureClass)
            assertNull(joined.destination)
            assertArrayEquals("original".toByteArray(), f.provider.file.readBytes())
            assertEquals(0, f.provider.writes)
            assertEquals(if (kind in listOf("range", "owner")) listOf(1L) else listOf(1L, 2L), source.acks)
            val settled = worker.settleSource(1000)
            assertFalse(settled.finishAcknowledged)
            assertTrue(settled.closeAcknowledged)
            assertEquals(1, source.closes)
        }
    }

    @Test fun blockedProviderCancellationRetainsWorkerAndNeverReplaysDestinationWrite() = fixture { f ->
        val destination = f.selected()
        f.provider.hold = true
        val source = Source(destination.binding, ByteArray(200) { 3 })
        val worker = f.start(destination, source)
        assertTrue(f.provider.entered.await(3, TimeUnit.SECONDS))
        assertNull(worker.await(1))
        assertThrows(IllegalStateException::class.java) { worker.settleSource(1000) }
        assertThrows(IllegalStateException::class.java) { SafCopyWorker.start(destination, source, { true }, 5000) }
        val sameUri = f.selected()
        assertThrows(IllegalStateException::class.java) { SafCopyWorker.start(sameUri, Source(sameUri.binding, byteArrayOf(1)), { true }, 5000) }
        worker.cancel()
        f.provider.release.countDown()
        val joined = requireNotNull(worker.await(5000))
        assertTrue(joined.cancelled)
        assertNotNull(joined.failureClass)
        assertNull(joined.destination)
        assertTrue(destination.snapshot().getBoolean("write_entered"))
        assertEquals(0, joined.descriptorCloseDebt)
        assertFalse(worker.settleSource(1000).finishAcknowledged)
        assertEquals(1, f.provider.writes)
        assertEquals(1, source.closes)
        val retained = SafCopyDestination.inspect(f.context, destination.request)
        assertTrue(retained.getBoolean("write_entered"))
        val recovery = SafCopyDestination.recover(f.context, destination.request)
        assertTrue(recovery.destinationWriteEntered && recovery.historicalWorkerJoined)
        assertFalse(recovery.readbackVerified)
        assertEquals(1, f.provider.writes)
        assertEquals(0, f.provider.deletes)
    }

    @Test fun writeOnlyResultDoesNotInventReadbackAndMalformedResultStaysConsumed() {
        fixture { f ->
            val destination = f.destination()
            assertTrue(destination.selected(destination.request, Activity.RESULT_OK,
                f.result().setFlags(Intent.FLAG_GRANT_WRITE_URI_PERMISSION or Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION), { true }))
            val source = Source(destination.binding, ByteArray(0))
            val worker = f.start(destination, source)
            val evidence = requireNotNull(requireNotNull(worker.await(5000)).destination)
            assertTrue(evidence.outputClosed)
            assertFalse(evidence.readbackMatched)
            assertEquals(0, f.provider.reads)
            assertEquals(listOf("wt"), f.provider.modes)
            assertEquals(0L, f.provider.file.length())
            worker.settleSource(1000)
        }
        fixture { f ->
            val destination = f.destination()
            assertThrows(IllegalArgumentException::class.java) {
                destination.selected(destination.request, Activity.RESULT_OK, Intent().setData(Uri.parse("file:///not-a-document")), { true })
            }
            assertEquals("result_received", destination.snapshot().getString("phase"))
            assertThrows(IllegalStateException::class.java) { destination.selected(destination.request, Activity.RESULT_OK, f.result(), { true }) }
            assertEquals(0, f.provider.writes)
        }
    }

    @Test fun readbackMismatchAndLostFinishAckRemainExplicitWithoutWriteOrAckReplay() {
        for (corrupt in listOf(true, false)) fixture { f ->
            val destination = f.selected()
            f.provider.corruptReadback = corrupt
            val source = Source(destination.binding, "payload".toByteArray())
            source.failFinishAck = !corrupt
            val worker = f.start(destination, source)
            val joined = requireNotNull(worker.await(5000))
            assertEquals(corrupt, joined.failureClass != null)
            val settled = worker.settleSource(1000)
            assertFalse(settled.finishAcknowledged)
            assertTrue(settled.closeAcknowledged)
            assertEquals(1, source.closes)
            assertEquals(settled, worker.settleSource(1000))
            assertEquals(1, f.provider.writes)
            assertEquals(if (corrupt) 0 else 1, source.finishAckAttempts)
        }
    }

    @Test fun laterOriginalLocalClosureRetiresOnlyJoinedExactWorkerWithoutUpgradingCopyAck() = fixture { f ->
        val destination = f.selected()
        val binding = destination.binding
        val port = object : NativeSafCopyPort {
            override val owner = binding.owner
            var last = 0L
            var requests = 0
            var closes = 0
            val complete = FolderRequesterClosure(true, true, true, false, true)
            val partial = complete.copy(journalSettled = false)
            override fun context() = FolderRequesterContext(owner, binding.peerAccount, binding.peerDevice,
                binding.resource, binding.session, binding.exportId, binding.exportRevision)
            override fun request(operation: org.json.JSONObject, signal: CancellationSignal, deadlineNanos: Long): FolderRequesterReply {
                requests++
                val value = when (operation.getString("kind")) {
                    "open_copy" -> org.json.JSONObject().put("kind", "copy_opened").put("descriptor", org.json.JSONObject()
                        .put("token", "original-token").put("item", binding.item).put("version", "version").put("size", 0))
                    "finish_copy" -> org.json.JSONObject().put("kind", "copy_complete").put("completion", org.json.JSONObject()
                        .put("token", "original-token").put("version", "version").put("size", 0)
                        .put("sha256", "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855").put("eof", true))
                    "close_copy" -> org.json.JSONObject().put("kind", "copy_closed").put("token", "original-token")
                    else -> error("Unexpected operation")
                }
                return FolderRequesterReply(++last, listOf(value))
            }
            override fun acknowledge(requestId: Long) { assertEquals(last, requestId) }
            override fun stopAdmission() = Unit
            override fun closeAndSettle(deadlineNanos: Long): FolderRequesterClosure { closes++; return partial }
            override fun requireOriginalClosure(proof: FolderRequesterClosure) { check(proof === complete) }
        }
        val source = NativeSafCopySource(binding, port)
        val worker = f.start(destination, source)
        val otherSource = NativeSafCopySource(binding, port)
        val otherProof = otherSource.retirementProof(port.complete)
        assertThrows(IllegalStateException::class.java) { worker.retireAfterOriginalClosure(otherProof) }
        assertThrows(IllegalStateException::class.java) { source.retirementProof(port.complete.copy()) }
        val joined = requireNotNull(worker.await(5000))
        assertTrue(joined.joinReceiptDurable)
        val settlement = worker.settleSource(1000)
        assertTrue(settlement.finishAcknowledged)
        assertFalse(settlement.closeAcknowledged)
        assertFalse(worker.ownershipRetired())
        val originalProof = source.retirementProof(port.complete)
        val requests = port.requests
        worker.retireAfterOriginalClosure(originalProof)
        assertTrue(worker.ownershipRetired())
        assertEquals(settlement, worker.settleSource(1000))
        assertEquals(requests, port.requests)
        assertEquals(1, port.closes)
        assertTrue(destination.snapshot().getBoolean("original_local_owner_retired"))
        assertFalse(destination.snapshot().getBoolean("close_acknowledged"))
        assertTrue(SafCopyDestination.recover(f.context, destination.request).sourceCleanupUnknown)
        assertEquals(1, f.provider.writes)
    }

    private class Source(override val binding: SafCopyBinding, val bytes: ByteArray,
        private val onAck: (Long) -> Unit = {}) : SafCopySource {
        var lastId = 0
        val acks = mutableListOf<Long>()
        var closes = 0
        var badDigest = false
        var badRange = false
        var badCompletion = ""
        var failFinishAck = false
        var finishAckAttempts = 0
        var beforeRead: () -> Unit = {}
        private var finishId = 0L
        val opened = SafCopyOpened("original-token", binding.item, "source-version", bytes.size.toLong())
        override fun open(signal: CancellationSignal, deadlineNanos: Long) = SafCopyReply((++lastId).toLong(), opened)
        override fun read(token: String, offset: Long, length: Int, signal: CancellationSignal, deadlineNanos: Long): SafCopyReply<SafCopyRange> {
            assertEquals(opened.token, token)
            beforeRead()
            return SafCopyReply((++lastId).toLong(), SafCopyRange(offset + if (badRange) 1 else 0,
                bytes.copyOfRange(offset.toInt(), offset.toInt() + length)))
        }
        override fun finish(token: String, signal: CancellationSignal, deadlineNanos: Long): SafCopyReply<SafCopyComplete> {
            assertEquals(opened.token, token)
            finishId = (++lastId).toLong()
            val digest = if (badDigest) "0".repeat(64) else java.security.MessageDigest.getInstance("SHA-256")
                .digest(bytes).joinToString("") { "%02x".format(it.toInt() and 255) }
            return SafCopyReply(finishId, SafCopyComplete(if (badCompletion == "token") "other-token" else token,
                if (badCompletion == "version") "other-version" else opened.version, opened.size, digest, badCompletion != "eof"))
        }
        override fun acknowledge(requestId: Long) {
            if (requestId == finishId) {
                finishAckAttempts++
                if (failFinishAck) error("Injected acknowledgment uncertainty")
            } else onAck(requestId)
            check(requestId !in acks)
            acks += requestId
        }
        override fun closeCopy(token: String, deadlineNanos: Long): Boolean {
            assertEquals(opened.token, token); closes++; return true
        }
        override fun cancel() = Unit
    }

    private class Documents(val file: File) : DocumentsProvider() {
        var writes = 0
        val modes = mutableListOf<String>()
        var reads = 0
        var deletes = 0
        var hold = false
        var corruptReadback = false
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
        override fun onCreate() = true
        override fun queryRoots(projection: Array<out String>?): Cursor = MatrixCursor(arrayOf(DocumentsContract.Root.COLUMN_ROOT_ID))
        override fun queryDocument(documentId: String, projection: Array<out String>?): Cursor = MatrixCursor(arrayOf(
            DocumentsContract.Document.COLUMN_DOCUMENT_ID, DocumentsContract.Document.COLUMN_DISPLAY_NAME,
            DocumentsContract.Document.COLUMN_MIME_TYPE, DocumentsContract.Document.COLUMN_FLAGS,
            DocumentsContract.Document.COLUMN_SIZE)).apply {
            addRow(arrayOf<Any?>(documentId, "copy.bin", "application/octet-stream", DocumentsContract.Document.FLAG_SUPPORTS_WRITE, file.length()))
        }
        override fun queryChildDocuments(parentDocumentId: String, projection: Array<out String>?, sortOrder: String?): Cursor =
            MatrixCursor(arrayOf(DocumentsContract.Document.COLUMN_DOCUMENT_ID))
        override fun openDocument(documentId: String, mode: String, signal: CancellationSignal?): ParcelFileDescriptor {
            check(documentId == "selected")
            modes += mode
            if (mode.contains('w')) {
                writes++
                if (hold) {
                    entered.countDown()
                    // Model a provider that does not promptly honor cancellation; release remains owned.
                    var released = false
                    val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5)
                    while (!released && System.nanoTime() < deadline) {
                        try { released = release.await(20, TimeUnit.MILLISECONDS) } catch (_: InterruptedException) { }
                    }
                    check(released) { "Owned provider gate was not released" }
                }
            } else {
                reads++
                if (corruptReadback) file.appendBytes(byteArrayOf(0))
            }
            return ParcelFileDescriptor.open(file, ParcelFileDescriptor.parseMode(mode))
        }
        override fun deleteDocument(documentId: String) { deletes++; error("Destination deletion is forbidden") }
    }

    private class Fixture {
        val app: Application = RuntimeEnvironment.getApplication()
        val owned = File(app.cacheDir, "saf-copy-${UUID.randomUUID()}").also { check(it.mkdir()) }
        val context = object : ContextWrapper(app) {
            override fun getApplicationContext(): Context = this
            override fun getNoBackupFilesDir() = File(owned, "private").also { it.mkdirs() }
        }
        val provider = Documents(File(owned, "document").also { it.writeText("original") })
        val uri: Uri = DocumentsContract.buildDocumentUri(AUTHORITY, "selected")
        val other: Uri = DocumentsContract.buildDocumentUri(AUTHORITY, "other")
        val workers = mutableListOf<SafCopyWorker>()
        init {
            val info = ProviderInfo().apply {
                authority = AUTHORITY; name = Documents::class.java.name; packageName = app.packageName
                exported = true; grantUriPermissions = true
                readPermission = "android.permission.MANAGE_DOCUMENTS"; writePermission = readPermission
            }
            provider.attachInfo(context, info)
            ShadowContentResolver.registerProviderInternal(AUTHORITY, provider)
            shadowOf(app.packageManager).addResolveInfoForIntent(Intent(DocumentsContract.PROVIDER_INTERFACE), ResolveInfo().apply { providerInfo = info })
        }
        fun destination(): SafCopyDestination {
            val owner = SafExportOwner("a".repeat(64), 7, "b".repeat(64), app.packageName, "c".repeat(64), "d".repeat(32))
            val resource = SafExportResource("app-resource", "resource", "e".repeat(64))
            val binding = SafCopyBinding(owner, "f".repeat(64), "1".repeat(64), resource, "session", "export", 3,
                "original-item", UUID.randomUUID().toString().replace("-", ""))
            return SafCopyDestination.create(context, SafCopyPickerRequest(binding, "application/octet-stream", "copy.bin"))
        }
        fun result(target: Uri = uri) = Intent().setData(target).setFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or
            Intent.FLAG_GRANT_WRITE_URI_PERMISSION or Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION)
        fun selected() = destination().also { assertTrue(it.selected(it.request, Activity.RESULT_OK, result(), { true })) }
        fun start(destination: SafCopyDestination, source: SafCopySource, current: () -> Boolean = { true }) =
            SafCopyWorker.start(destination, source, current, 5000).also { workers += it }
        fun close() {
            provider.release.countDown()
            workers.forEach { worker ->
                if (worker.await(1) == null) worker.cancel()
                check(worker.await(5000) != null) { "Owned copy worker did not join" }
                worker.settleSource(1000)
            }
            context.contentResolver.persistedUriPermissions.filter { it.uri.authority == AUTHORITY }.forEach {
                context.contentResolver.releasePersistableUriPermission(it.uri,
                    (if (it.isReadPermission) Intent.FLAG_GRANT_READ_URI_PERMISSION else 0) or
                        (if (it.isWritePermission) Intent.FLAG_GRANT_WRITE_URI_PERMISSION else 0))
            }
            check(owned.deleteRecursively())
        }
    }
    private fun fixture(test: (Fixture) -> Unit) {
        val f = Fixture()
        var failure: Throwable? = null
        try { test(f) } catch (caught: Throwable) { failure = caught; throw caught }
        finally { try { f.close() } catch (cleanup: Throwable) { if (failure == null) throw cleanup else failure.addSuppressed(cleanup) } }
    }
    companion object { private const val AUTHORITY = "centeral.copy.fixture" }
}
