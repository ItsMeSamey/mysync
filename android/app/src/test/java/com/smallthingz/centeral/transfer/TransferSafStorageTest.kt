package com.smallthingz.centeral.transfer

import android.app.Application
import android.content.ContentProvider
import android.content.ContentValues
import android.content.Context
import android.content.ContextWrapper
import android.content.Intent
import android.content.pm.ProviderInfo
import android.content.res.AssetFileDescriptor
import android.database.Cursor
import android.database.MatrixCursor
import android.net.Uri
import android.os.ParcelFileDescriptor
import android.os.CancellationSignal
import android.os.Bundle
import android.provider.OpenableColumns
import android.system.ErrnoException
import android.system.OsConstants
import java.io.File
import java.io.FileNotFoundException
import java.io.FileOutputStream
import java.io.RandomAccessFile
import java.util.UUID
import java.util.concurrent.atomic.AtomicReference
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import org.junit.After
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import org.robolectric.shadows.ShadowContentResolver

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, manifest = Config.NONE, shadows = [DirectoryChannelShadowLinux::class, DirectoryChannelShadowBlockGuardOs::class])
class TransferSafStorageTest {
    private lateinit var owned: File
    private lateinit var context: Context
    private lateinit var provider: Documents
    private var mediaProvider: AutomaticMedia? = null
    private lateinit var storage: SafTransferStorage
    private val flags = Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION

    @Before fun setup() {
        val app = RuntimeEnvironment.getApplication()
        owned = File(app.cacheDir, "transfer-saf-${UUID.randomUUID()}").also { check(it.mkdir()) }
        context = object : ContextWrapper(app) {
            override fun getApplicationContext(): Context = this
            override fun getNoBackupFilesDir(): File = File(owned, "private").also { it.mkdirs() }
            override fun getExternalFilesDir(type: String?): File = File(owned, "external").also { it.mkdirs() }
        }
        provider = Documents(File(owned, "documents").also { it.mkdir() })
        provider.attachInfo(context, ProviderInfo().apply { authority = "transfer.fixture" })
        ShadowContentResolver.registerProviderInternal("transfer.fixture", provider)
        storage = SafTransferStorage(context)
    }

    @After fun cleanup() {
        provider.closePipes()
        mediaProvider?.closeDescriptors()
        assertTrue(owned.deleteRecursively())
    }

    @Test fun outgoingUsesOpaqueResolverUriAndRetainsAnImmutablePreparedCopy() {
        val bytes = "Selected provider bytes".toByteArray()
        val uri = provider.document("opaque%2Fdocument%3A52", "notes.txt", bytes)
        // A share-sheet source has only temporary READ access, never an invented persistable grant.
        val prepared = storage.prepareOutgoing(uri, Intent.FLAG_GRANT_READ_URI_PERMISSION, "1".repeat(32))
        assertEquals("notes.txt", prepared.offer.fileName)
        assertEquals(bytes.size.toLong(), prepared.offer.size)
        assertEquals(transferSha256(bytes), prepared.offer.sha256)
        assertArrayEquals(bytes, prepared.stage.readBytes())
        provider.file(uri).writeText("The original changed after selection")
        val resumed = storage.prepareOutgoing(uri, Intent.FLAG_GRANT_READ_URI_PERMISSION, prepared.offer.id)
        assertEquals(prepared.offer, resumed.offer)
        assertArrayEquals(bytes, resumed.stage.readBytes())
        assertTrue(prepared.stage.canonicalPath.startsWith(context.noBackupFilesDir.canonicalPath + File.separator))
        assertEquals(0, provider.writes)
    }

    @Test fun outgoingPickerRequiresReadAndResumesWithoutPersistingSourceAccess() {
        val bytes = "Picked document".toByteArray()
        val uri = provider.document("picked", "picked.txt", bytes)
        val persistable = Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION
        val prepared = storage.prepareOutgoing(uri, Intent.FLAG_GRANT_READ_URI_PERMISSION or persistable, "1".repeat(32))
        assertFalse(context.contentResolver.persistedUriPermissions.any { it.uri == uri })
        assertThrows(IllegalArgumentException::class.java) { storage.prepareOutgoing(uri, persistable, "2".repeat(32)) }
        assertTrue(provider.file(uri).delete())
        val resumed = SafTransferStorage(context).prepareOutgoing(uri, 0, prepared.offer.id)
        assertEquals(prepared.offer, resumed.offer)
        assertArrayEquals(bytes, resumed.stage.readBytes())
    }

    @Test fun completedOutgoingRetiresOnlyPrivateStageAndNeverRepreparesOriginal() {
        val bytes = "completed outgoing".toByteArray()
        val uri = provider.document("outgoing-completed", "sent.txt", bytes)
        val prepared = storage.prepareOutgoing(uri, Intent.FLAG_GRANT_READ_URI_PERMISSION, "9".repeat(32))
        assertTrue(prepared.stage.isFile)
        storage.retireCompletedOutgoing(prepared) { true }
        assertFalse(prepared.stage.exists())
        assertArrayEquals(bytes, provider.file(uri).readBytes())
        storage.retireCompletedOutgoing(prepared) { true }
        assertThrows(IllegalStateException::class.java) {
            SafTransferStorage(context).prepareOutgoing(uri, Intent.FLAG_GRANT_READ_URI_PERMISSION, prepared.offer.id)
        }
        assertFalse(prepared.stage.exists())
        assertArrayEquals(bytes, provider.file(uri).readBytes())
    }

    @Test fun resumeDiscardsOnlyUncheckpointedSuffixAndRejectsAlteredPrefix() {
        val bytes = "abcdef".toByteArray()
        val binding = binding(bytes)
        storage.receive(binding).use { it.append(0, bytes.copyOfRange(0, 3)); assertEquals(3L, it.nextOffset) }
        val stage = privateStage(binding)
        FileOutputStream(stage, true).use { it.write("not checkpointed".toByteArray()) }
        storage.receive(binding).use {
            assertEquals(3L, it.nextOffset)
            assertArrayEquals("abc".toByteArray(), stage.readBytes())
            it.append(3, bytes.copyOfRange(3, 6))
        }
        RandomAccessFile(stage, "rw").use { it.seek(0); it.writeByte('x'.code) }
        assertThrows(IllegalStateException::class.java) { storage.receive(binding) }
        assertArrayEquals("xbcdef".toByteArray(), stage.readBytes())
        assertEquals(0, provider.writes)
    }

    @Test fun changedPeerCannotConsumeAnotherTransfersCheckpoint() {
        val binding = binding("abcdef".toByteArray())
        storage.receive(binding).use { it.append(0, "abc".toByteArray()) }
        val otherPeer = binding.copy(peerDevice = "d".repeat(64))
        storage.receive(otherPeer).use { assertEquals(0L, it.nextOffset) }
        storage.receive(binding).use { assertEquals(3L, it.nextOffset) }
        assertNotEquals(binding.storageKey(), otherPeer.storageKey())
        assertEquals(0, provider.writes)
    }

    @Test fun batchedOffsetsSurviveReopenAndFinishWithTheOriginalDigest() {
        val bytes = "abcdef".toByteArray()
        val binding = binding(bytes)
        val destination = provider.document("batch", "received.txt", ByteArray(0))
        storage.receive(binding).use { stage ->
            stage.chooseNewDestination(destination, flags)
            stage.append(0, bytes.copyOfRange(0, 1))
            assertEquals(listOf(3L, 6L), stage.appendBatch(listOf(
                TransferFrame.Chunk(1, bytes.copyOfRange(1, 3)),
                TransferFrame.Chunk(3, bytes.copyOfRange(3, 6)),
            )))
            assertEquals(6L, stage.nextOffset)
        }
        storage.receive(binding).use { stage ->
            assertEquals(6L, stage.nextOffset)
            stage.finish()
            assertTrue(stage.committed)
        }
        assertArrayEquals(bytes, provider.file(destination).readBytes())
        assertEquals(1, provider.writes)
    }

    @Test fun invalidBatchTailAndOverCapLeaveCheckpointAndHandleUsable() {
        val bytes = ByteArray(20) { it.toByte() }
        val binding = binding(bytes)
        storage.receive(binding).use { stage ->
            stage.append(0, bytes.copyOfRange(0, 1))
            val journal = File(privateStage(binding).parentFile!!, "journal.json")
            val savedJournal = journal.readBytes()
            assertThrows(IllegalArgumentException::class.java) {
                stage.appendBatch(listOf(TransferFrame.Chunk(1, byteArrayOf(1)),
                    TransferFrame.Chunk(3, byteArrayOf(3))))
            }
            assertThrows(IllegalArgumentException::class.java) {
                stage.appendBatch((1..17).map { TransferFrame.Chunk(it.toLong(), byteArrayOf(it.toByte())) })
            }
            assertArrayEquals(savedJournal, journal.readBytes())
            assertArrayEquals(bytes.copyOfRange(0, 1), privateStage(binding).readBytes())
            stage.append(1, bytes.copyOfRange(1, 20))
            assertEquals(20L, stage.nextOffset)
        }
    }

    @Test fun cancelledPartialBatchPoisonsHandleAndReopenKeepsOnlyDurablePrefix() {
        val bytes = "abcdef".toByteArray()
        val binding = binding(bytes)
        val file = privateStage(binding)
        storage.receive(binding).use { stage ->
            stage.append(0, bytes.copyOfRange(0, 1))
            assertThrows(Exception::class.java) {
                stage.appendBatch(listOf(TransferFrame.Chunk(1, bytes.copyOfRange(1, 3)),
                    TransferFrame.Chunk(3, bytes.copyOfRange(3, 6)))) { file.length() > 1L }
            }
            assertTrue("The cancellation interrupted an actual stage write", file.length() > 1L)
            assertEquals(1L, stage.nextOffset)
            assertThrows(IllegalStateException::class.java) { stage.append(1, bytes.copyOfRange(1, 6)) }
        }
        storage.receive(binding).use { stage ->
            assertEquals(1L, stage.nextOffset)
            assertArrayEquals(bytes.copyOfRange(0, 1), file.readBytes())
            assertEquals(listOf(3L, 6L), stage.appendBatch(listOf(
                TransferFrame.Chunk(1, bytes.copyOfRange(1, 3)),
                TransferFrame.Chunk(3, bytes.copyOfRange(3, 6)),
            )))
        }
    }

    @Test fun journalFailureReturnsNoOffsetsAndReopenDiscardsUncheckpointedBatch() {
        val bytes = "abcdef".toByteArray()
        val binding = binding(bytes)
        val file = privateStage(binding)
        storage.receive(binding).use { stage ->
            stage.append(0, bytes.copyOfRange(0, 1))
            val journal = File(file.parentFile!!, "journal.json")
            val savedJournal = journal.readBytes()
            val blockedJournal = File(file.parentFile!!, "journal.next").also { check(it.mkdir()) }
            try {
                assertThrows(FileNotFoundException::class.java) {
                    stage.appendBatch(listOf(TransferFrame.Chunk(1, bytes.copyOfRange(1, 3)),
                        TransferFrame.Chunk(3, bytes.copyOfRange(3, 6))))
                }
                assertArrayEquals(bytes, file.readBytes())
                assertArrayEquals(savedJournal, journal.readBytes())
                assertEquals(1L, stage.nextOffset)
                assertThrows(IllegalStateException::class.java) { stage.append(1, bytes.copyOfRange(1, 6)) }
            } finally { assertTrue(blockedJournal.delete()) }
        }
        storage.receive(binding).use { stage ->
            assertEquals(1L, stage.nextOffset)
            assertArrayEquals(bytes.copyOfRange(0, 1), file.readBytes())
        }
        assertEquals(0, provider.writes)
    }

    @Test fun committedReceiptLookupCreatesNothingAndDoesNotRecheckChangedUserDocument() {
        val bytes = "received once".toByteArray()
        val binding = binding(bytes)
        val directory = privateStage(binding).parentFile!!
        assertFalse(directory.exists())
        assertFalse(storage.hasCommittedReceipt(binding))
        assertFalse(directory.exists())
        val destination = provider.document("receipt", "receipt.txt", ByteArray(0))
        storage.receive(binding).use {
            it.chooseNewDestination(destination, flags)
            it.append(0, bytes)
            assertFalse(storage.hasCommittedReceipt(binding))
            it.finish()
        }
        val journal = File(directory, "journal.json")
        val originalJournal = journal.readBytes()
        assertFalse(privateStage(binding).exists())
        val writes = provider.writes
        provider.file(destination).writeText("User changed the document after receipt")
        provider.beforeReadOpen = { error("Historical receipt lookup must not open the document") }
        assertTrue(storage.hasCommittedReceipt(binding))
        assertEquals(SavedDocument(destination.toString(), "receipt.txt"), storage.committedReceipt(binding))
        assertEquals(writes, provider.writes)
        assertArrayEquals(originalJournal, journal.readBytes())
        assertFalse(privateStage(binding).exists())
        SafTransferStorage(context).receive(binding).use {
            assertTrue(it.committed)
            assertEquals(bytes.size.toLong(), it.nextOffset)
            assertEquals(SavedDocument(destination.toString(), "receipt.txt"), it.finish())
        }
        assertFalse(privateStage(binding).exists())
        assertEquals("User changed the document after receipt", provider.file(destination).readText())
        val other = binding.copy(peerDevice = "d".repeat(64))
        assertFalse(storage.hasCommittedReceipt(other))
        assertFalse(privateStage(other).parentFile!!.exists())
    }

    @Test fun savedButUnsyncedSafDestinationRetainsPrivateCopy() {
        val bytes = "readback is not a durability proof".toByteArray()
        val b = binding(bytes)
        val destination = provider.document("unsynced", "received.txt", ByteArray(0))
        val unsupported = SafTransferStorage(context) {
            throw ErrnoException("fsync", OsConstants.EINVAL)
        }
        unsupported.receive(b).use {
            it.chooseNewDestination(destination, flags)
            it.append(0, bytes)
            assertEquals(destination.toString(), it.finish().uri)
            assertTrue(it.committed)
        }
        assertArrayEquals(bytes, provider.file(destination).readBytes())
        assertArrayEquals(bytes, privateStage(b).readBytes())
        assertTrue(unsupported.hasCommittedReceipt(b))
        // Existing duplicates are only retired by an explicit exact-owner
        // maintenance action. Changed destination or owner retains the bytes.
        provider.file(destination).writeText("user changed destination")
        SafTransferStorage(context).receive(b).use {
            assertFalse(it.retireHistoricalSavedDuplicate { false })
            assertFalse(it.retireHistoricalSavedDuplicate { true })
        }
        assertArrayEquals(bytes, privateStage(b).readBytes())
        provider.file(destination).writeBytes(bytes)
        // Retirement during the final durability barrier must not delete
        // the still-owned exact stage despite an otherwise valid destination.
        var ownerCurrent = true
        val retiring = SafTransferStorage(context) { fd ->
            android.system.Os.fsync(fd)
            ownerCurrent = false
        }
        retiring.receive(b).use {
            assertFalse(it.retireHistoricalSavedDuplicate { ownerCurrent })
        }
        assertArrayEquals(bytes, privateStage(b).readBytes())
        SafTransferStorage(context).receive(b).use {
            assertTrue(it.retireHistoricalSavedDuplicate { true })
        }
        assertFalse(privateStage(b).exists())
        assertArrayEquals(bytes, provider.file(destination).readBytes())
    }

    @Test fun remappedProviderInodeDuringRetirementFsyncRetainsOriginalStage() {
        val bytes = "same bytes but replaced provider inode".toByteArray()
        val b = binding(bytes)
        val destination = provider.document("remap-during-sync", "received.txt", ByteArray(0))
        var syncs = 0
        val original = provider.file(destination)
        val old = File(original.parentFile, "previous-inode")
        val remapping = SafTransferStorage(context) { fd ->
            android.system.Os.fsync(fd)
            if (++syncs == 2) {
                assertTrue(original.renameTo(old))
                original.writeBytes(bytes)
            }
        }
        remapping.receive(b).use {
            it.chooseNewDestination(destination, flags); it.append(0, bytes)
            assertEquals(destination.toString(), it.finish().uri)
            assertTrue(it.committed)
        }
        assertTrue(syncs >= 2)
        assertArrayEquals(bytes, original.readBytes())
        assertArrayEquals(bytes, old.readBytes())
        assertArrayEquals(bytes, privateStage(b).readBytes())
    }

    @Test
    @Config(sdk = [28], shadows = [DirectoryChannelShadowLinux::class, DirectoryChannelShadowBlockGuardOs::class])
    fun legacyPublishedPathReplacedWithSymlinkRetainsStage() {
        val bytes = "legacy exact bytes".toByteArray()
        val b = ownBinding(bytes)
        val unsupported = SafTransferStorage(context) {
            throw ErrnoException("fsync", OsConstants.EINVAL)
        }
        val saved = unsupported.receive(b).use { stage ->
            stage.prepareAutomatic(autoOwner(), "legacy", localDevice) { false }
            stage.append(0, bytes)
            stage.finish()
        }
        val target = File(checkNotNull(Uri.parse(saved.uri).path))
        val original = File(checkNotNull(target.parentFile), "original-retained")
        assertTrue(target.renameTo(original))
        java.nio.file.Files.createSymbolicLink(target.toPath(), original.toPath())
        SafTransferStorage(context).receive(b).use {
            assertFalse(it.retireHistoricalSavedDuplicate { true })
        }
        assertArrayEquals(bytes, privateStage(b).readBytes())
        assertArrayEquals(bytes, original.readBytes())
        assertTrue(java.nio.file.Files.isSymbolicLink(target.toPath()))
    }

    @Test fun completedOutgoingChangedPrivateStageIsRetained() {
        val bytes = "outgoing".toByteArray()
        val uri = provider.document("modified-outgoing-private", "sent.txt", bytes)
        val prepared = storage.prepareOutgoing(uri, Intent.FLAG_GRANT_READ_URI_PERMISSION, "8".repeat(32))
        val changed = "modified".toByteArray()
        prepared.stage.writeBytes(changed)
        storage.retireCompletedOutgoing(prepared) { true }
        assertArrayEquals(changed, prepared.stage.readBytes())
        assertArrayEquals(bytes, provider.file(uri).readBytes())
    }

    @Test fun nonemptyDestinationIsNeverOpenedForWriteOrChanged() {
        val bytes = "incoming".toByteArray()
        val destination = provider.document("existing", "existing.txt", "User data".toByteArray())
        storage.receive(binding(bytes)).use {
            it.append(0, bytes)
            assertThrows(IllegalStateException::class.java) { it.chooseNewDestination(destination, flags) }
            assertNull(it.destinationUri)
            val fresh = provider.document("changed-after-selection", "fresh.txt", ByteArray(0))
            it.chooseNewDestination(fresh, flags)
            provider.file(fresh).writeText("Created after the picker returned")
            assertThrows(IllegalStateException::class.java) { it.finish() }
            assertEquals("Created after the picker returned", provider.file(fresh).readText())
            assertFalse(it.pendingCommit)
        }
        assertEquals("User data", provider.file(destination).readText())
        assertEquals(0, provider.writes)
    }

    @Test fun interruptedReadbackRecoversWithoutRepeatingTheDocumentWrite() {
        val bytes = "new document bytes".toByteArray()
        val binding = binding(bytes)
        val destination = provider.document("fresh", "received.txt", ByteArray(0))
        storage.receive(binding).use {
            it.chooseNewDestination(destination, flags)
            it.append(0, bytes)
            provider.failNextReadAfterWrite = true
            assertThrows(PendingDocumentCommitException::class.java) { it.finish() }
            assertTrue(it.pendingCommit)
            assertFalse(it.committed)
        }
        assertEquals(1, provider.writes)
        assertArrayEquals(bytes, provider.file(destination).readBytes())
        storage.receive(binding).use {
            assertTrue(it.pendingCommit)
            assertEquals(SavedDocument(destination.toString(), "received.txt"), it.finish())
            assertTrue(it.committed)
        }
        assertEquals("Recovery must only read", 1, provider.writes)
    }

    @Test fun cancelledPendingCommitDoesNotRetryEvenIfTheDocumentIsStillEmpty() {
        val bytes = "incoming".toByteArray()
        val binding = binding(bytes)
        val destination = provider.document("cancelled", "cancelled.txt", ByteArray(0))
        provider.onWriteOpen = { storage.cancelPendingIo() }
        storage.receive(binding).use {
            it.chooseNewDestination(destination, flags)
            it.append(0, bytes)
            assertThrows(PendingDocumentCommitException::class.java) { it.finish() }
            assertTrue(it.pendingCommit)
        }
        provider.onWriteOpen = {}
        storage.receive(binding).use {
            assertThrows(PendingDocumentCommitException::class.java) { it.finish() }
            assertFalse(it.committed)
        }
        assertEquals(1, provider.writes)
        assertEquals(0L, provider.file(destination).length())
    }

    @Test fun ownedCancellationSignalReleasesABlockedProviderOpenBeforeWorkerJoin() {
        val source = provider.document("blocked", "blocked.txt", "bytes".toByteArray())
        val entered = CountDownLatch(1)
        val released = CountDownLatch(1)
        val failure = AtomicReference<Throwable?>()
        provider.beforeReadOpen = { signal ->
            requireNotNull(signal).setOnCancelListener { released.countDown() }
            entered.countDown()
            check(released.await(3, TimeUnit.SECONDS)) { "Owned cancellation signal was not delivered" }
            signal.throwIfCanceled()
        }
        val worker = Thread({
            try { storage.prepareOutgoing(source, flags, "3".repeat(32)) }
            catch (error: Throwable) { failure.set(error) }
        }, "owned-blocked-transfer").also { it.start() }
        try {
            assertTrue(entered.await(3, TimeUnit.SECONDS))
            storage.cancelPendingIo()
            worker.join(3000)
            assertFalse("Cancellation request is not itself worker completion", worker.isAlive)
            assertNotNull(failure.get())
            assertEquals(0, provider.writes)
        } finally {
            released.countDown()
            worker.join(3000)
            assertFalse("Owned worker must close", worker.isAlive)
        }
    }

    @Test fun pipeProviderUsesCloseAndReadbackWithoutRequiringPosixFsync() {
        storage = SafTransferStorage(context) { fail("A pipe destination must not require provider fsync") }
        val bytes = ByteArray(MAX_TRANSFER_CHUNK + 7) { (it % 251).toByte() }
        val destination = provider.document("cloud", "cloud.bin", ByteArray(0))
        provider.pipeWrites = true
        storage.receive(binding(bytes)).use {
            it.chooseNewDestination(destination, flags)
            it.append(0, bytes.copyOfRange(0, MAX_TRANSFER_CHUNK))
            it.append(MAX_TRANSFER_CHUNK.toLong(), bytes.copyOfRange(MAX_TRANSFER_CHUNK, bytes.size))
            assertEquals(destination.toString(), it.finish().uri)
            assertTrue(it.committed)
        }
        assertArrayEquals(bytes, provider.file(destination).readBytes())
        assertEquals(listOf("wa"), provider.writeModes)
        provider.assertPipesClosed()
    }

    @Test fun unsupportedProviderFsyncStillRequiresSuccessfulCloseAndFullReadback() {
        storage = SafTransferStorage(context) { throw ErrnoException("provider fsync", OsConstants.EOPNOTSUPP) }
        val bytes = "proxy provider".toByteArray()
        val destination = provider.document("proxy", "proxy.txt", ByteArray(0))
        storage.receive(binding(bytes)).use {
            it.chooseNewDestination(destination, flags)
            it.append(0, bytes)
            assertEquals(destination.toString(), it.finish().uri)
            assertTrue(it.committed)
        }
        assertArrayEquals(bytes, provider.file(destination).readBytes())
    }

    @Test fun genuineProviderFsyncFailureRemainsPendingUntilReadOnlyRecovery() {
        var syncCalls = 0
        storage = SafTransferStorage(context) { syncCalls++; throw ErrnoException("provider fsync", OsConstants.EIO) }
        val bytes = "provider failure".toByteArray()
        val destination = provider.document("io-failure", "failure.txt", ByteArray(0))
        storage.receive(binding(bytes)).use {
            it.chooseNewDestination(destination, flags)
            it.append(0, bytes)
            assertThrows(PendingDocumentCommitException::class.java) { it.finish() }
            assertTrue(it.pendingCommit)
            assertFalse(it.committed)
            assertEquals(destination.toString(), it.finish().uri)
        }
        assertEquals(1, provider.writes)
        assertEquals("Recovery must not repeat provider fsync or write", 1, syncCalls)
    }

    private fun ownBinding(bytes: ByteArray) = binding(bytes).copy(peerAccount = "a".repeat(64))
    private fun autoOwner() = TransferOwner("a".repeat(64), 1, "d".repeat(64))
    private val localDevice = "e".repeat(64)

    @Test fun automaticReservationPersistsAcrossRestartBeforeAnyPublicAllocation() {
        org.robolectric.shadows.ShadowEnvironment.setExternalStorageState(android.os.Environment.MEDIA_MOUNTED)
        val bytes = "durable prefix".toByteArray(); val b = ownBinding(bytes)
        storage.receive(b).use { stage ->
            stage.prepareAutomatic(autoOwner(), "original", localDevice) { false }
            assertNull(stage.destinationUri)
            stage.append(0, bytes.copyOfRange(0, 3))
        }
        SafTransferStorage(context).receive(b).use { stage ->
            assertEquals(3L, stage.nextOffset)
            assertThrows(IllegalStateException::class.java) { stage.prepareAutomatic(autoOwner(), "original", localDevice) { true } }
            assertThrows(IllegalStateException::class.java) { stage.prepareAutomatic(autoOwner(), "new", localDevice) { false } }
            stage.prepareAutomatic(autoOwner(), "new", localDevice) { it == "original" }
            stage.append(3, bytes.copyOfRange(3, bytes.size))
            assertNull(stage.destinationUri)
        }
    }

    @Test fun automaticRejectsForeignBindingAndWrongLocalDevice() {
        storage.receive(binding(byteArrayOf(1))).use { stage ->
            assertThrows(IllegalStateException::class.java) { stage.prepareAutomatic(autoOwner(), "foreign", localDevice) { true } }
        }
        storage.receive(ownBinding(byteArrayOf(1))).use { stage ->
            assertThrows(IllegalStateException::class.java) { stage.prepareAutomatic(autoOwner(), "self", "c".repeat(64)) { true } }
        }
    }

    @Test fun automaticKeepsOldExactSafDestinationAndHistoricalReceipt() {
        val bytes = "no overwrite".toByteArray(); val b = ownBinding(bytes)
        val uri = provider.document("exact-old", b.offer.fileName, ByteArray(0))
        storage.receive(b).use { stage ->
            stage.chooseNewDestination(uri, flags)
            stage.prepareAutomatic(autoOwner(), "original", localDevice) { false }
            stage.append(0, bytes)
            assertEquals(uri.toString(), stage.finish().uri)
        }
        assertArrayEquals(bytes, provider.file(uri).readBytes())
        assertEquals(1, provider.writes)
        assertEquals(uri.toString(), storage.committedReceipt(b)?.uri)
        SafTransferStorage(context).receive(b).use { stage ->
            stage.prepareAutomatic(autoOwner(), "new", localDevice) { it == "original" }
            assertEquals(uri.toString(), stage.finish().uri)
        }
        assertEquals(1, provider.writes)
    }

    @Test fun automaticCancellationBeforeAllocationLeavesNoDestination() {
        org.robolectric.shadows.ShadowEnvironment.setExternalStorageState(android.os.Environment.MEDIA_MOUNTED)
        val bytes = "pending".toByteArray(); val b = ownBinding(bytes)
        storage.receive(b).use { stage ->
            stage.prepareAutomatic(autoOwner(), "original", localDevice) { false }
            stage.append(0, bytes)
            assertThrows(java.util.concurrent.CancellationException::class.java) { stage.finish { true } }
            assertFalse(stage.committed); assertNull(stage.destinationUri)
        }
        assertNull(storage.committedReceipt(b))
    }

    @Test fun automaticCollisionNamePreservesExtensionAndValidUnicodeBound() {
        assertEquals("report (1).txt", collisionName("report.txt", 1))
        assertEquals("README (2)", collisionName("README", 2))
        val name = "😀".repeat(62) + ".txt"
        val next = collisionName(name, 10)
        assertTrue(validTransferFileName(next)); assertTrue(next.endsWith(" (10).txt"))
    }

    @Test fun automaticMediaStoreOwnedPendingRowPublishesOnceWithCollisionSafeName() {
        org.robolectric.shadows.ShadowEnvironment.setExternalStorageState(android.os.Environment.MEDIA_MOUNTED)
        val media = automaticMedia()
        val bytes = "actual staged bytes".toByteArray(); val b = ownBinding(bytes)
        storage.receive(b).use { stage ->
            stage.prepareAutomatic(autoOwner(), "original", localDevice) { false }
            stage.append(0, bytes)
            val saved = stage.finish()
            assertEquals("received (1).txt", saved.displayName)
            assertArrayEquals(bytes, media.file.readBytes())
            assertFalse(media.pending)
        }
        assertEquals(1, media.inserts); assertEquals(1, media.writes); assertEquals(1, media.updates)
        SafTransferStorage(context).receive(b).use { stage -> assertEquals("received (1).txt", stage.finish().displayName) }
        assertEquals(1, media.inserts); assertEquals(1, media.writes); assertEquals(1, media.updates)
    }

    @Test fun automaticMediaStoreUnknownPublicationReconcilesOriginalWithoutReplaying() {
        org.robolectric.shadows.ShadowEnvironment.setExternalStorageState(android.os.Environment.MEDIA_MOUNTED)
        val media = automaticMedia(); media.failAfterPublish = true
        val bytes = "uncertain receipt".toByteArray(); val b = ownBinding(bytes)
        storage.receive(b).use { stage ->
            stage.prepareAutomatic(autoOwner(), "original", localDevice) { false }
            stage.append(0, bytes)
            val failure = assertThrows(IllegalStateException::class.java) { stage.finish() }
            assertEquals("Publish receipt lost after effect", failure.message)
            assertEquals(1, media.updates)
            assertFalse(stage.committed)
        }
        SafTransferStorage(context).receive(b).use { stage ->
            assertEquals("received (1).txt", stage.finish().displayName)
            assertArrayEquals(bytes, media.file.readBytes())
        }
        assertEquals(1, media.inserts); assertEquals(1, media.writes); assertEquals(1, media.updates)
    }

    @Test fun automaticMediaRecoversOriginalUnmaterializedReservationWithoutAnotherInsert() {
        org.robolectric.shadows.ShadowEnvironment.setExternalStorageState(android.os.Environment.MEDIA_MOUNTED)
        val media = automaticMedia().apply { failAfterInsert = true }
        val bytes = "original lazy row".toByteArray(); val b = ownBinding(bytes)
        storage.receive(b).use { stage ->
            stage.prepareAutomatic(autoOwner(), "original", localDevice) { false }
            stage.append(0, bytes)
            assertThrows(IllegalStateException::class.java) { stage.finish() }
            assertNull(stage.destinationUri)
            assertFalse(media.file.exists())
        }
        SafTransferStorage(context).receive(b).use { stage ->
            assertEquals("received (1).txt", stage.finish().displayName)
        }
        assertArrayEquals(bytes, media.file.readBytes())
        assertEquals(1, media.inserts); assertEquals(1, media.writes); assertEquals(1, media.updates)
    }

    @Test fun automaticMediaRecoversAfterNonTruncatingOpenBeforeWritingCheckpoint() {
        org.robolectric.shadows.ShadowEnvironment.setExternalStorageState(android.os.Environment.MEDIA_MOUNTED)
        val media = automaticMedia().apply { failAfterMaterialize = true }
        val bytes = "one actual payload".toByteArray(); val b = ownBinding(bytes)
        storage.receive(b).use { stage ->
            stage.prepareAutomatic(autoOwner(), "original", localDevice) { false }
            stage.append(0, bytes)
            assertThrows(IllegalStateException::class.java) { stage.finish() }
            assertNotNull(stage.destinationUri)
            assertEquals(0L, media.file.length())
        }
        SafTransferStorage(context).receive(b).use { stage ->
            assertEquals("received (1).txt", stage.finish().displayName)
        }
        assertArrayEquals(bytes, media.file.readBytes())
        assertEquals(1, media.inserts); assertEquals(2, media.writes); assertEquals(1, media.updates)
    }

    @Test fun automaticMediaNeverWritesOverAnUnexpectedNonemptyPendingMarker() {
        org.robolectric.shadows.ShadowEnvironment.setExternalStorageState(android.os.Environment.MEDIA_MOUNTED)
        val original = "must remain unchanged".toByteArray()
        val media = automaticMedia().apply { existingBytes = original }
        val bytes = "offered data".toByteArray(); val b = ownBinding(bytes)
        storage.receive(b).use { stage ->
            stage.prepareAutomatic(autoOwner(), "original", localDevice) { false }
            stage.append(0, bytes)
            val failure = assertThrows(IllegalStateException::class.java) { stage.finish() }
            assertTrue(failure.message.orEmpty().contains("not empty"))
        }
        assertArrayEquals(original, media.file.readBytes())
        SafTransferStorage(context).receive(b).use { stage ->
            assertThrows(IllegalStateException::class.java) { stage.finish() }
        }
        assertArrayEquals(original, media.file.readBytes())
        assertTrue(media.pending); assertEquals(1, media.inserts); assertEquals(0, media.updates)
    }

    @Test fun startupRecoveryOnlyPublishesOriginalAuthenticatedFullReservation() {
        org.robolectric.shadows.ShadowEnvironment.setExternalStorageState(android.os.Environment.MEDIA_MOUNTED)
        val media = automaticMedia().apply { failAfterInsert = true }
        val bytes = "startup original".toByteArray(); val b = ownBinding(bytes)
        val partial = ownBinding("incomplete".toByteArray())
        storage.receive(partial).use { stage ->
            stage.prepareAutomatic(autoOwner(), "partial", localDevice) { false }
            stage.append(0, byteArrayOf('i'.code.toByte()))
        }
        storage.receive(b).use { stage ->
            stage.prepareAutomatic(autoOwner(), "original", localDevice) { false }
            stage.append(0, bytes)
            assertThrows(IllegalStateException::class.java) { stage.finish() }
        }
        var authCalls = 0
        val restarted = SafTransferStorage(context)
        assertEquals(AutomaticRecoveryResult(0, 0), restarted.recoverAutomaticReservations(
            autoOwner().copy(accountId = "f".repeat(64)), b.appId,
            authorize = { _, _ -> error("Wrong account must not be authorized") }, stopped = { false }))
        assertEquals(AutomaticRecoveryResult(0, 1), restarted.recoverAutomaticReservations(
            autoOwner(), b.appId, authorize = { _, _ -> "f".repeat(64) }, stopped = { false }))
        assertTrue(media.pending); assertFalse(media.file.exists())
        restarted.receive(b).use {
            assertEquals(AutomaticRecoveryResult(0, 1), restarted.recoverAutomaticReservations(
                autoOwner(), b.appId, authorize = { _, _ -> error("Locked original must not be authorized") }, stopped = { false }))
        }
        assertEquals(AutomaticRecoveryResult(1, 0), restarted.recoverAutomaticReservations(
            autoOwner().copy(providerGeneration = "f".repeat(64)), b.appId, authorize = { bound, attempts ->
                authCalls++; assertEquals(b, bound)
                assertEquals(listOf(AutomaticReceiveAttempt("original", "d".repeat(64), 1)), attempts)
                localDevice
            }, stopped = { false }))
        assertEquals(1, authCalls)
        assertArrayEquals(bytes, media.file.readBytes())
        assertEquals(1, media.inserts); assertEquals(1, media.writes); assertEquals(1, media.updates)
        assertEquals("received (1).txt", restarted.committedReceipt(b)?.displayName)
        assertNull(restarted.committedReceipt(partial))
        assertEquals(AutomaticRecoveryResult(0, 0), restarted.recoverAutomaticReservations(
            autoOwner(), b.appId, authorize = { _, _ -> error("Published original must not replay") }, stopped = { false }))
    }

    @Test fun startupRecoveryDoesNotTruncateOrPublishAlteredPrivateStage() {
        org.robolectric.shadows.ShadowEnvironment.setExternalStorageState(android.os.Environment.MEDIA_MOUNTED)
        val media = automaticMedia().apply { failAfterInsert = true }
        val bytes = "verified before crash".toByteArray(); val b = ownBinding(bytes)
        storage.receive(b).use { stage ->
            stage.prepareAutomatic(autoOwner(), "original", localDevice) { false }
            stage.append(0, bytes)
            assertThrows(IllegalStateException::class.java) { stage.finish() }
        }
        val file = privateStage(b)
        val altered = bytes + byteArrayOf(1)
        file.writeBytes(altered)
        assertEquals(AutomaticRecoveryResult(0, 1), SafTransferStorage(context)
            .recoverAutomaticReservations(autoOwner(), b.appId,
                authorize = { _, _ -> error("Altered stage must not be authorized") }, stopped = { false }))
        assertArrayEquals(altered, file.readBytes())
        assertTrue(media.pending); assertFalse(media.file.exists())
        assertEquals(1, media.inserts); assertEquals(0, media.updates)
    }

    @Test fun startupRecoveryDoesNotReplayUncertainPayloadWrite() {
        org.robolectric.shadows.ShadowEnvironment.setExternalStorageState(android.os.Environment.MEDIA_MOUNTED)
        val media = automaticMedia()
        val bytes = "payload effect uncertain".toByteArray(); val b = ownBinding(bytes)
        val interrupted = SafTransferStorage(context, syncProviderDescriptor = { error("Sync receipt unavailable") })
        interrupted.receive(b).use { stage ->
            stage.prepareAutomatic(autoOwner(), "original", localDevice) { false }
            stage.append(0, bytes)
            assertThrows(IllegalStateException::class.java) { stage.finish() }
            assertNotNull(stage.destinationUri); assertFalse(stage.committed)
        }
        assertArrayEquals(bytes, media.file.readBytes())
        assertEquals(AutomaticRecoveryResult(0, 0), SafTransferStorage(context)
            .recoverAutomaticReservations(autoOwner(), b.appId,
                authorize = { _, _ -> error("Uncertain writing phase must not replay") }, stopped = { false }))
        assertTrue(media.pending)
        assertEquals(1, media.inserts); assertEquals(1, media.writes); assertEquals(0, media.updates)
    }


    @Test fun automaticMediaFinalFsyncFailureReportsExactCategoryAndRetainsStage() {
        org.robolectric.shadows.ShadowEnvironment.setExternalStorageState(android.os.Environment.MEDIA_MOUNTED)
        val media = automaticMedia()
        val bytes = "isolated automatic final durability diagnostic".toByteArray(); val b = ownBinding(bytes)
        val categories = mutableListOf<String>(); var syncs = 0
        val diagnostic = SafTransferStorage(context, retirementDiagnostic = { categories.add(it) }) { fd ->
            if (++syncs == 2) throw ErrnoException("synthetic final fsync", OsConstants.EBADF)
            android.system.Os.fsync(fd)
        }
        diagnostic.receive(b).use { stage ->
            stage.prepareAutomatic(autoOwner(), "diagnostic", localDevice) { false }
            stage.append(0, bytes); assertNotNull(stage.finish().uri); assertTrue(stage.committed)
        }
        assertEquals(2, syncs); assertEquals(listOf("destination-fsync errno=${OsConstants.EBADF}"), categories)
        assertArrayEquals(bytes, privateStage(b).readBytes()); assertArrayEquals(bytes, media.file.readBytes())
        assertTrue(diagnostic.hasCommittedReceipt(b)); assertFalse(media.pending)
    }

    @Test fun oneShotSavedReclaimResumesAfterOwnerRetirementAndNeverRescansAfterCompletion() {
        val bytes = "verified duplicate bytes".toByteArray()
        val first = binding(bytes)
        val second = first.copy(offer = first.offer.copy(id = "3".repeat(32)))
        val pending = first.copy(offer = first.offer.copy(id = "4".repeat(32)))
        val unsupported = SafTransferStorage(context) { throw ErrnoException("fsync", OsConstants.EINVAL) }
        listOf(first, second).forEachIndexed { index, b ->
            val uri = provider.document("maintenance-$index", "received.txt", ByteArray(0))
            unsupported.receive(b).use { stage ->
                stage.chooseNewDestination(uri, flags); stage.append(0, bytes); assertNotNull(stage.finish())
            }
            assertTrue(privateStage(b).exists())
        }
        unsupported.receive(pending).use { it.append(0, bytes) }
        val owner = autoOwner(); var current = true
        val tested = SafTransferStorage(context)
        tested.beginSavedReclaim(owner, first.appId, localDevice) { current }!!.use { cursor ->
            // Final owner retires during the exact proof. No stage removed,
            // no completion marker, and no old owner reactivation.
            var steps = 0
            while (current) {
                cursor.step({ current }, { current = false; false })
                check(++steps <= 3)
            }
            assertTrue(privateStage(first).exists()); assertTrue(privateStage(second).exists())
        }
        current = true
        tested.beginSavedReclaim(owner, first.appId, localDevice) { current }!!.use { cursor ->
            var done: SavedStageReclaimResult? = null; var steps = 0
            while (done == null) {
                when (val step = cursor.step({ current }, { true })) {
                    SavedReclaimStep.More -> Unit
                    is SavedReclaimStep.Complete -> done = step.result
                    SavedReclaimStep.Paused -> fail("Unexpected pause")
                }
                check(++steps <= 4)
            }
            assertEquals(SavedStageReclaimResult(2, bytes.size.toLong() * 2, 1, 0), done)
        }
        assertFalse(privateStage(first).exists()); assertFalse(privateStage(second).exists())
        assertArrayEquals(bytes, privateStage(pending).readBytes())
        // Completed exact device/policy marker refuses a new directory scan,
        // even if a future unresolved stage appears; explicit owner retry remains.
        val later = first.copy(offer = first.offer.copy(id = "5".repeat(32)))
        val uri = provider.document("maintenance-later", "received.txt", ByteArray(0))
        unsupported.receive(later).use { it.chooseNewDestination(uri, flags);it.append(0, bytes);it.finish() }
        assertTrue(privateStage(later).exists())
        assertNull(SafTransferStorage(context).beginSavedReclaim(owner, first.appId, localDevice) { true })
        assertArrayEquals(bytes, privateStage(later).readBytes())
    }

    private fun ctimeShifted(value: android.system.StructStat): android.system.StructStat {
        val original = value.st_ctim
        val changed = android.system.StructTimespec(original.tv_sec,
            (original.tv_nsec + 1L) % 1_000_000_000L)
        return android.system.StructStat(value.st_dev, value.st_ino, value.st_mode, value.st_nlink,
            value.st_uid, value.st_gid, value.st_rdev, value.st_size, value.st_atim,
            value.st_mtim, changed, value.st_blksize, value.st_blocks)
    }

    private enum class CtimeCase { Stable, Settles, ContentChanged, CtimeContinues, RowChanged, InodeReplaced, VolumeChanged, NullPending, Trashed }
    private fun mediaCtimeCase(case: CtimeCase) {
        org.robolectric.shadows.ShadowEnvironment.setExternalStorageState(android.os.Environment.MEDIA_MOUNTED)
        val media = automaticMedia()
        val bytes = "exact staged opaque content".toByteArray(); val b = ownBinding(bytes)
        val categories = mutableListOf<String>(); var stats = 0; var versionCalls = 0; var syncs = 0
        var original: android.system.StructStat? = null
        media.onWitnessQuery = {
            if (case == CtimeCase.RowChanged && media.witnessQueries == 2) media.generationModified++
            if (case == CtimeCase.NullPending) media.nullPendingWitness = true
            if (case == CtimeCase.Trashed) media.trashedWitness = true
            if (case == CtimeCase.InodeReplaced && media.witnessQueries == 1) {
                assertTrue(media.file.renameTo(File(media.file.parentFile, "original-media-inode")))
                media.file.writeBytes(bytes)
            }
        }
        val tested = SafTransferStorage(context, retirementDiagnostic = { categories.add(it) },
            savedDestinationStat = { fd ->
                val actual = android.system.Os.fstat(fd); stats++
                when {
                    stats == 1 && case != CtimeCase.Stable -> {
                        original = actual
                        ctimeShifted(actual)
                    }
                    stats == 2 && case == CtimeCase.ContentChanged -> {
                        // Real equal-length different bytes, with the exact
                        // ctime-only observation modeled before re-read.
                        media.file.writeBytes(bytes.map { (it.toInt() xor 1).toByte() }.toByteArray())
                        checkNotNull(original)
                    }
                    stats == 3 && case == CtimeCase.CtimeContinues -> ctimeShifted(actual)
                    else -> actual
                }
            }, savedMediaVersion = {
                versionCalls++
                if (case == CtimeCase.VolumeChanged && versionCalls >= 3) "new-fixture-volume" else "fixture-volume"
            }) { fd -> syncs++; android.system.Os.fsync(fd) }
        tested.receive(b).use { stage ->
            stage.prepareAutomatic(autoOwner(), "ctime-fixture", localDevice) { false }
            stage.append(0, bytes); assertNotNull(stage.finish().uri); assertTrue(stage.committed)
        }
        assertTrue(tested.hasCommittedReceipt(b)); assertFalse(media.pending)
        if (case == CtimeCase.Stable || case == CtimeCase.Settles) {
            assertFalse(privateStage(b).exists()); assertTrue(categories.isEmpty())
            assertEquals(2, syncs); assertArrayEquals(bytes, media.file.readBytes())
            if (case == CtimeCase.Stable) {
                assertEquals(4, stats); assertEquals(0, versionCalls); assertEquals(0, media.witnessQueries)
            } else {
                assertEquals(7, stats); assertEquals(4, versionCalls); assertEquals(2, media.witnessQueries)
            }
        } else {
            assertArrayEquals(bytes, privateStage(b).readBytes())
            assertEquals(1, categories.size)
            when(case) {
                CtimeCase.ContentChanged -> assertEquals("destination-ctime-revalidation-hash", categories.single())
                CtimeCase.CtimeContinues -> assertEquals("destination-ctime-revalidation-stat fields=ctime", categories.single())
                CtimeCase.RowChanged, CtimeCase.VolumeChanged -> assertEquals("destination-ctime-row-after", categories.single())
                CtimeCase.NullPending, CtimeCase.Trashed -> assertEquals("destination-ctime-row-before", categories.single())
                CtimeCase.InodeReplaced -> assertTrue(categories.single().startsWith("destination-ctime-revalidation-stat"))
                else -> error("unexpected fixture case")
            }
        }
        assertEquals(1, media.inserts); assertEquals(1, media.writes); assertEquals(1, media.updates)
    }

    @Test fun mediaStableRetirementDoesNotRequeryOrRehash() = mediaCtimeCase(CtimeCase.Stable)
    @Test fun ownedPublishedMediaCtimeOnlySettlesWithOneExactRevalidation() = mediaCtimeCase(CtimeCase.Settles)
    @Test fun ownedPublishedMediaCtimeOnlySameSizeContentChangeRetainsStage() = mediaCtimeCase(CtimeCase.ContentChanged)
    @Test fun ownedPublishedMediaContinuedCtimeChangeRetainsStage() = mediaCtimeCase(CtimeCase.CtimeContinues)
    @Test fun ownedPublishedMediaGenerationChangeRetainsStage() = mediaCtimeCase(CtimeCase.RowChanged)
    @Test fun ownedPublishedMediaReplacedInodeRetainsStage() = mediaCtimeCase(CtimeCase.InodeReplaced)
    @Test fun ownedPublishedMediaVolumeVersionChangeRetainsStage() = mediaCtimeCase(CtimeCase.VolumeChanged)
    @Test fun ownedPublishedMediaNullPendingWitnessRetainsStage() = mediaCtimeCase(CtimeCase.NullPending)
    @Test fun ownedPublishedMediaTrashedWitnessRetainsStage() = mediaCtimeCase(CtimeCase.Trashed)

    @Test fun genericSafCtimeOnlyDoesNotUseOwnedMediaRevalidation() {
        val bytes = "generic exact content".toByteArray(); val b = binding(bytes)
        val uri = provider.document("generic-ctime", "received.txt", ByteArray(0))
        var stats = 0; val categories = mutableListOf<String>()
        val tested = SafTransferStorage(context, retirementDiagnostic = { categories.add(it) },
            savedDestinationStat = { fd ->
                val actual = android.system.Os.fstat(fd)
                if (++stats == 1) ctimeShifted(actual) else actual
            }, savedMediaVersion = { error("Generic SAF must never query MediaStore") })
        tested.receive(b).use { stage ->
            stage.chooseNewDestination(uri, flags); stage.append(0, bytes)
            assertEquals(uri.toString(), stage.finish().uri); assertTrue(stage.committed)
        }
        assertEquals(2, stats); assertEquals(listOf("destination-stat-after-read fields=ctime"), categories)
        assertArrayEquals(bytes, privateStage(b).readBytes()); assertArrayEquals(bytes, provider.file(uri).readBytes())
    }

    @Test fun savedIdentityDiagnosticNamesOnlyExactChangedFieldsAndIgnoresAtime() {
        fun ts(nano: Long) = android.system.StructTimespec(10L, nano)
        fun stat(dev: Long = 1, ino: Long = 2, mode: Int = 0x81a4, size: Long = 69,
            links: Long = 1, atime: Long = 1, mtime: Long = 2, ctime: Long = 3) =
            android.system.StructStat(dev, ino, mode, links, 1000, 1000, 0L, size,
                ts(atime), ts(mtime), ts(ctime), 4096L, 1L)
        val original = stat()
        fun fields(other: android.system.StructStat) =
            savedIdentityMismatchFields(savedIdentityMismatchMask(original, other))
        assertEquals("", fields(stat(atime = 99)))
        assertEquals("", fields(stat(links = 2))) // original required positive, not equal
        assertEquals("dev", fields(stat(dev = 10)))
        assertEquals("ino", fields(stat(ino = 11)))
        assertEquals("mode", fields(stat(mode = 0x8180)))
        assertEquals("size", fields(stat(size = 70)))
        assertEquals("nlink_nonpositive", fields(stat(links = 0)))
        assertEquals("mtime", fields(stat(mtime = 4)))
        // Same size, same mtime, different ctime nanosecond remains unsafe.
        assertEquals("ctime", fields(stat(ctime = 4)))
        assertEquals("dev+ino+mode+size+nlink_nonpositive+mtime+ctime",
            fields(stat(dev = 10, ino = 11, mode = 0x8180, size = 70, links = 0, mtime = 4, ctime = 5)))
        assertEquals("nlink_nonpositive", savedIdentityMismatchFields(savedIdentityMismatchMask(stat(links = 0), original)))
    }

    private fun automaticMedia(): AutomaticMedia {
        val media = AutomaticMedia(File(owned, "media-row"), context.packageName)
        media.attachInfo(context, ProviderInfo().apply { authority = "media" })
        ShadowContentResolver.registerProviderInternal("media", media)
        mediaProvider = media
        return media
    }

    /** Models native Downloads ownership/collision behavior; actual platform is separately qualified. */
    internal class AutomaticMedia(val file: File, private val owner: String) : ContentProvider() {
        private val item = Uri.parse("content://media/external_primary/downloads/12")
        var name = ""; var pending = false; var inserts = 0; var writes = 0; var updates = 0
        var failAfterPublish = false
        var failAfterInsert = false
        var failAfterMaterialize = false
        var existingBytes: ByteArray? = null
        var generationModified = 2L; var witnessQueries = 0; var onWitnessQuery: () -> Unit = {}
        var nullPendingWitness = false; var trashedWitness = false
        private val regularDescriptors = mutableListOf<ParcelFileDescriptor>()
        fun closeDescriptors() { regularDescriptors.forEach { it.close() } }
        override fun onCreate() = true
        override fun getType(uri: Uri) = "application/octet-stream"
        override fun query(uri: Uri, projection: Array<out String>?, selection: String?, selectionArgs: Array<out String>?, sortOrder: String?): Cursor {
            val columns = checkNotNull(projection)
            if ("generation_modified" in columns) { witnessQueries++; onWitnessQuery() }
            return MatrixCursor(columns).apply {
                if (inserts != 0 && (selectionArgs == null || (pending && selectionArgs.first() == name))) addRow(Array<Any?>(columns.size) { index ->
                    when (columns[index]) { "_id" -> 12L; "_display_name" -> name; "is_pending" -> if (nullPendingWitness && "generation_modified" in columns) null else if (pending) 1 else 0;
                        "owner_package_name" -> owner; "relative_path" -> "Download/MySync/"; "generation_added" -> 1L;
                        "generation_modified" -> generationModified; "is_trashed" -> if (trashedWitness) 1 else 0; else -> error("unexpected projection") }
                })
            }
        }
        override fun insert(uri: Uri, values: ContentValues?): Uri {
            check(inserts++ == 0); val v = checkNotNull(values)
            check(v.getAsString("relative_path") == "Download/MySync/" && v.getAsInteger("is_pending") == 1)
            name = v.getAsString("_display_name"); pending = true
            // A platform MediaStore insertion can reserve only metadata, with no file
            // until a writable open. Reproduce that actual native behavior here.
            check(!file.exists())
            existingBytes?.let { file.writeBytes(it) }
            if (failAfterInsert) error("Insert receipt lost after effect")
            return item
        }
        override fun openFile(uri: Uri, mode: String): ParcelFileDescriptor {
            check(uri == item)
            if (mode == "r") {
                if (!file.exists()) throw FileNotFoundException("Pending row has no backing file")
            } else {
                check(pending && mode == "wa"); writes++
                if (failAfterMaterialize) {
                    failAfterMaterialize = false
                    check(file.createNewFile())
                    error("Writable open receipt lost before any bytes")
                }
            }
            return ParcelFileDescriptor.open(file, ParcelFileDescriptor.parseMode(mode)).also { descriptor ->
                regularDescriptors += descriptor
                DirectoryChannelShadowLinux.trackProviderDescriptor(descriptor.fileDescriptor, file.toPath())
            }
        }
        override fun update(uri: Uri, values: ContentValues?, selection: String?, selectionArgs: Array<out String>?): Int {
            check(uri == item && pending && updates++ == 0)
            check(checkNotNull(values).getAsString("_display_name") == "received.txt" && values.getAsInteger("is_pending") == 0)
            name = "received (1).txt"; pending = false
            if (failAfterPublish) error("Publish receipt lost after effect")
            return 1
        }
        override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?): Int = error("No deletion")
    }

    private fun binding(bytes: ByteArray) = TransferBinding("com.smallthingz.centeral.files.qa",
        "a".repeat(64), "b".repeat(64), "c".repeat(64),
        TransferOffer("2".repeat(32), "received.txt", bytes.size.toLong(), transferSha256(bytes)))

    private fun privateStage(binding: TransferBinding): File =
        File(context.noBackupFilesDir, "file-transfers-v1/in-${binding.storageKey()}/stage.bin")

    internal class Documents(private val root: File) : ContentProvider() {
        private val files = linkedMapOf<String, Pair<File, String>>()
        private class Pipe(val input: ParcelFileDescriptor, val output: ParcelFileDescriptor, val file: File) {
            var drainStarted = false
        }
        private val pipes = mutableListOf<Pipe>()
        private val regularDescriptors = mutableListOf<ParcelFileDescriptor>()
        private var pipeFailure: Throwable? = null
        var writes = 0
        val writeModes = mutableListOf<String>()
        var failNextReadAfterWrite = false
        private var failReads = 0
        var pipeWrites = false
        var onWriteOpen: () -> Unit = {}
        var beforeReadOpen: ((CancellationSignal?) -> Unit)? = null

        fun document(opaqueId: String, name: String, bytes: ByteArray): Uri {
            val uri = Uri.parse("content://transfer.fixture/document/$opaqueId")
            val file = File(root, UUID.randomUUID().toString()).also { it.writeBytes(bytes) }
            files[uri.toString()] = file to name
            return uri
        }
        fun file(uri: Uri): File = requireNotNull(files[uri.toString()]).first
        override fun onCreate() = true
        override fun getType(uri: Uri) = "application/octet-stream"
        override fun query(uri: Uri, projection: Array<out String>?, selection: String?,
            selectionArgs: Array<out String>?, sortOrder: String?): Cursor {
            val entry = files[uri.toString()] ?: throw FileNotFoundException()
            val columns = projection ?: arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE)
            return MatrixCursor(columns).apply {
                val row = Array<Any?>(columns.size) { index ->
                    if (columns[index] == OpenableColumns.DISPLAY_NAME) entry.second else entry.first.length()
                }
                addRow(row)
            }
        }
        override fun openFile(uri: Uri, mode: String): ParcelFileDescriptor {
            val file = file(uri)
            if (mode == "r") {
                pipeFailure?.let { throw IOExceptionForTest(it) }
                // Robolectric createPipe is a pair of regular-file handles, so a concurrent
                // reader can observe EOF before any write. Drain only after actual writer
                // closure, then let production reopen and verify the real received bytes.
                // This models provider completion; it does not qualify kernel pipe blocking.
                for (pipe in pipes.filter { it.file == file && !it.drainStarted }) {
                    check(!pipe.output.fileDescriptor.valid()) { "Readback began before the provider writer closed" }
                    pipe.drainStarted = true
                    try {
                        ParcelFileDescriptor.AutoCloseInputStream(pipe.input).use { input ->
                            FileOutputStream(file, true).use { output -> input.copyTo(output) }
                        }
                    } catch (failure: Throwable) {
                        pipeFailure = failure
                        throw failure
                    }
                    check(!pipe.input.fileDescriptor.valid()) { "Provider read descriptor did not close after EOF" }
                }
                if (failReads > 0) { failReads--; throw FileNotFoundException("Synthetic readback interruption") }
                return regularDescriptor(file, ParcelFileDescriptor.MODE_READ_ONLY)
            }
            check(mode == "wa") { "The receiver must never use a truncating provider mode" }
            writes++
            writeModes += mode
            onWriteOpen()
            if (failNextReadAfterWrite) { failNextReadAfterWrite = false; failReads++ }
            if (!pipeWrites) return regularDescriptor(file, ParcelFileDescriptor.parseMode(mode))
            val pipe = ParcelFileDescriptor.createPipe()
            pipes += Pipe(pipe[0], pipe[1], file)
            return pipe[1]
        }
        private fun regularDescriptor(file: File, mode: Int): ParcelFileDescriptor =
            ParcelFileDescriptor.open(file, mode).also { descriptor ->
                regularDescriptors += descriptor
                DirectoryChannelShadowLinux.trackProviderDescriptor(descriptor.fileDescriptor, file.toPath())
            }

        // ContentResolver routes read-mode asset opens through this cancellation-aware typed API.
        override fun openTypedAssetFile(uri: Uri, mimeTypeFilter: String, opts: Bundle?,
            signal: CancellationSignal?): AssetFileDescriptor? {
            beforeReadOpen?.invoke(signal)
            return super.openTypedAssetFile(uri, mimeTypeFilter, opts, signal)
        }

        override fun openAssetFile(uri: Uri, mode: String, signal: CancellationSignal?): AssetFileDescriptor? {
            if (mode == "r") beforeReadOpen?.invoke(signal)
            return super.openAssetFile(uri, mode, signal)
        }
        fun assertPipesClosed() {
            assertTrue("The fixture must exercise a provider pipe", pipes.isNotEmpty())
            for (pipe in pipes) {
                assertTrue("The provider must consume actual bytes through EOF", pipe.drainStarted)
                assertFalse("Provider input remains open", pipe.input.fileDescriptor.valid())
                assertFalse("Provider output remains open", pipe.output.fileDescriptor.valid())
            }
            assertNull(pipeFailure)
        }
        fun closePipes() {
            var failure: Throwable? = null
            fun attempt(close: () -> Unit) {
                try { close() } catch (caught: Throwable) {
                    val previous = failure
                    if (previous == null) failure = caught else previous.addSuppressed(caught)
                }
            }
            regularDescriptors.forEach { descriptor -> attempt { descriptor.close() } }
            pipes.forEach { pipe ->
                attempt { pipe.output.close() }
                attempt { pipe.input.close() }
            }
            pipeFailure?.let { attempt { throw AssertionError(it) } }
            failure?.let { throw it }
        }
        override fun insert(uri: Uri, values: ContentValues?): Uri? = error("Storage must not create documents without the picker")
        override fun update(uri: Uri, values: ContentValues?, selection: String?, selectionArgs: Array<out String>?): Int = error("No document mutation API")
        override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?): Int = error("Never delete a user's document")
    }
    private class IOExceptionForTest(cause: Throwable) : java.io.IOException(cause)
}
