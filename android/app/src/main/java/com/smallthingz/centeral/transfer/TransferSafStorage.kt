package com.smallthingz.centeral.transfer

import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.ParcelFileDescriptor
import android.os.CancellationSignal
import android.provider.OpenableColumns
import android.system.Os
import android.system.OsConstants
import android.system.ErrnoException
import java.io.Closeable
import java.io.File
import java.io.FileInputStream
import java.io.FileOutputStream
import java.io.FileDescriptor
import java.io.IOException
import java.io.RandomAccessFile
import java.nio.channels.FileChannel
import java.nio.channels.FileLock
import java.nio.file.Files
import java.nio.file.LinkOption
import java.nio.file.StandardOpenOption
import java.security.MessageDigest
import java.util.concurrent.CancellationException
import java.util.concurrent.atomic.AtomicBoolean
import org.json.JSONObject

internal const val MAX_RECEIVE_BATCH_CHUNKS = 16

internal data class PreparedOutgoing(val offer: TransferOffer, val stage: File)
internal data class SavedDocument(val uri: String, val displayName: String)
internal class PendingDocumentCommitException(val documentUri: String, cause: Throwable? = null) :
    IOException("The document save is not confirmed. It will only be checked, never automatically written again.", cause)

/** All destination paths remain opaque SAF URIs. Only private staging uses java.io.File. */
internal class SafTransferStorage(context: Context,
    private val syncProviderDescriptor: (FileDescriptor) -> Unit = { Os.fsync(it) }) {
    private val context = context.applicationContext
    private val resolver = this.context.contentResolver
    private val root = File(transferPrivateRoot(this.context), "file-transfers-v1")
    private val ioMonitor = Any()
    private var activeIo: OwnedIo? = null

    init { privateDirectory(root) }

    /** Cancels only this adapter's current provider calls. The owner must still await the worker. */
    fun cancelPendingIo() {
        val operation = synchronized(ioMonitor) {
            activeIo?.also { it.cancelled.set(true) }
        } ?: return
        var failure: Throwable? = null
        try { operation.signal.cancel() } catch (error: Throwable) { failure = error }
        try { operation.closeOwned() } catch (error: Throwable) {
            if (failure == null) failure = error else failure.addSuppressed(error)
        }
        failure?.let { throw it }
    }

    fun prepareOutgoing(uri: Uri, flags: Int, offerId: String,
        cancelled: () -> Boolean = { false }): PreparedOutgoing = ioOperation { io ->
        val stop = { io.cancelled.get() || cancelled() }
        require(Regex("[0-9a-f]{32}").matches(offerId))
        requireDocumentUri(uri)
        val directory = File(root, "out-$offerId").also(::privateDirectory)
        PrivateLock(directory).use {
            val stage = File(directory, "stage.bin")
            val journal = File(directory, "journal.json")
            if (journal.exists()) {
                val saved = readJournal(journal)
                require(saved.getString("source_uri") == uri.toString()) { "Outgoing identity already belongs to another selection" }
                check(saved.getString("state") == "prepared") { "Previous preparation is incomplete; retain it and choose a new transfer identity" }
                val offer = TransferOffer.fromJson(saved.getJSONObject("offer"))
                require(offer.id == offerId)
                requirePrivateFile(stage)
                val actual = hashFile(stage, offer.size, stop)
                check(actual.second == offer.sha256) { "Prepared source changed" }
                return@ioOperation PreparedOutgoing(offer, stage)
            }
            check(!stage.exists()) { "Unjournaled outgoing stage must be preserved" }
            require(flags and Intent.FLAG_GRANT_READ_URI_PERMISSION != 0) { "The document selection must grant read access" }
            val name = documentName(uri, io).ifBlank { "Shared file" }
            require(validTransferFileName(name)) { "The selected document name cannot be transferred safely" }
            writeJournal(directory, JSONObject().put("schema", 1).put("source_uri", uri.toString())
                .put("state", "preparing").put("offer_id", offerId))
            val hash = MessageDigest.getInstance("SHA-256")
            var size = 0L
            check(stage.createNewFile())
            openInput(uri, io).use { input ->
                FileOutputStream(stage).use { output ->
                    val buffer = ByteArray(MAX_TRANSFER_CHUNK)
                    while (true) {
                        checkCancellation(stop)
                        val count = input.read(buffer)
                        if (count < 0) break
                        check(count > 0) { "Source stream made no progress" }
                        check(size <= Long.MAX_VALUE - count) { "Selected file exceeds supported size" }
                        output.write(buffer, 0, count)
                        hash.update(buffer, 0, count)
                        size += count
                    }
                    output.fd.sync()
                }
            }
            val offer = TransferOffer(offerId, name, size, hex(hash.digest()))
            writeJournal(directory, JSONObject().put("schema", 1).put("source_uri", uri.toString())
                .put("state", "prepared").put("offer", offer.toJson()))
            return@ioOperation PreparedOutgoing(offer, stage)
        }
    }

    fun receive(binding: TransferBinding): ReceiveStage = ReceiveStage(binding)

    /** Historical receipt only: never creates a stage or rereads the user's document. */
    fun hasCommittedReceipt(binding: TransferBinding): Boolean = committedReceipt(binding) != null

    fun committedReceipt(binding: TransferBinding): SavedDocument? {
        val directory = File(root, "in-${binding.storageKey()}")
        if (!Files.exists(directory.toPath(), LinkOption.NOFOLLOW_LINKS)) return null
        check(Files.isDirectory(directory.toPath(), LinkOption.NOFOLLOW_LINKS)) { "Invalid private transfer directory" }
        val file = File(directory, "journal.json")
        if (!Files.exists(file.toPath(), LinkOption.NOFOLLOW_LINKS)) return null
        val saved = readJournal(file)
        check(saved.keys().asSequence().toSet() == setOf("schema", "binding", "next_offset",
            "prefix_sha256", "state", "destination_uri", "destination_name")) { "Invalid private transfer journal fields" }
        check(saved.get("schema") == 1)
        check(TransferBinding.fromJson(saved.getJSONObject("binding")) == binding) { "Received transfer binding changed" }
        val offset = saved.transferLong("next_offset")
        check(offset in 0..binding.offer.size)
        val prefixHash = saved.transferString("prefix_sha256")
        check(Regex("[0-9a-f]{64}").matches(prefixHash))
        val state = saved.getString("state")
        check(state in setOf("receiving", "destination_selected", "commit_pending", "saved"))
        val uri = saved.optionalString("destination_uri")
        check((state == "receiving") == (uri == null))
        if (uri != null) requireDocumentUri(Uri.parse(uri))
        if (state == "commit_pending" || state == "saved") {
            check(offset == binding.offer.size && prefixHash == binding.offer.sha256)
        }
        if (state != "saved") return null
        val name = checkNotNull(saved.optionalString("destination_name"))
        return SavedDocument(checkNotNull(uri), name)
    }

    inner class ReceiveStage internal constructor(private val binding: TransferBinding) : Closeable {
        private val directory = File(root, "in-${binding.storageKey()}").also(::privateDirectory)
        private val lock = PrivateLock(directory)
        private val stage = File(directory, "stage.bin")
        private var journal: JSONObject
        private var prefix: MessageDigest
        private var closed = false
        private var poisoned = false

        val nextOffset: Long get() = journal.transferLong("next_offset")
        val destinationUri: String? get() = journal.optionalString("destination_uri")
        val committed: Boolean get() = journal.getString("state") == "saved"
        val pendingCommit: Boolean get() = journal.getString("state") == "commit_pending"

        init {
            try {
                val journalFile = File(directory, "journal.json")
                journal = if (journalFile.exists()) readJournal(journalFile) else {
                    if (!stage.exists()) check(stage.createNewFile())
                    requirePrivateFile(stage)
                    check(stage.length() == 0L) { "Unjournaled received bytes must be preserved" }
                    FileOutputStream(stage, true).use { it.fd.sync() }
                    JSONObject().put("schema", 1).put("binding", binding.toJson())
                        .put("next_offset", 0L).put("prefix_sha256", transferSha256(ByteArray(0)))
                        .put("state", "receiving").put("destination_uri", JSONObject.NULL)
                        .put("destination_name", JSONObject.NULL).also { writeJournal(directory, it) }
                }
                check(journal.keys().asSequence().toSet() == setOf("schema", "binding", "next_offset",
                    "prefix_sha256", "state", "destination_uri", "destination_name")) { "Invalid private transfer journal fields" }
                check(journal.get("schema") == 1)
                check(TransferBinding.fromJson(journal.getJSONObject("binding")) == binding) { "Received transfer binding changed" }
                check(nextOffset in 0..binding.offer.size)
                val state = journal.getString("state")
                check(state in setOf("receiving", "destination_selected", "commit_pending", "saved"))
                check((state == "receiving") == (destinationUri == null))
                if (destinationUri != null) requireDocumentUri(Uri.parse(destinationUri))
                requirePrivateFile(stage)
                check(stage.length() >= nextOffset) { "Checkpoint exceeds retained private bytes" }
                prefix = hashPrefix(stage, nextOffset, { false })
                check(snapshotHash(prefix) == journal.getString("prefix_sha256")) { "Checkpoint prefix changed" }
                if (state == "commit_pending" || state == "saved") {
                    check(nextOffset == binding.offer.size && snapshotHash(prefix) == binding.offer.sha256)
                }
                // Only our uncheckpointed private suffix is discarded, never a SAF document.
                if (stage.length() != nextOffset) RandomAccessFile(stage, "rw").use {
                    it.setLength(nextOffset)
                    it.fd.sync()
                }
            } catch (failure: Throwable) {
                lock.close()
                throw failure
            }
        }

        /** Caller must first match this result to its outstanding ACTION_CREATE_DOCUMENT token. */
        fun chooseNewDestination(uri: Uri, flags: Int): Unit = ioOperation { io ->
            checkOpen()
            check(destinationUri == null && journal.getString("state") == "receiving") {
                "A destination is already recorded; do not replace or retry an uncertain selection"
            }
            requireDocumentUri(uri)
            requireEmptyDocument(uri, io)
            val name = documentName(uri, io).ifBlank { binding.offer.fileName }
            persistGrantIfOffered(uri, flags,
                Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION)
            val changed = copyJournal().put("destination_uri", uri.toString())
                .put("destination_name", name).put("state", "destination_selected")
            checkpoint(changed)
        }

        fun append(offset: Long, bytes: ByteArray) {
            appendBatch(listOf(TransferFrame.Chunk(offset, bytes)))
        }

        /** Returned offsets are all durable; callers must acknowledge each in order. */
        fun appendBatch(chunks: List<TransferFrame.Chunk>, cancelled: () -> Boolean = { false }): List<Long> {
            checkOpen()
            check(journal.getString("state") in setOf("receiving", "destination_selected"))
            require(chunks.size in 1..MAX_RECEIVE_BATCH_CHUNKS)
            val startOffset = nextOffset
            var endOffset = startOffset
            val offsets = ArrayList<Long>(chunks.size)
            for (chunk in chunks) {
                checkCancellation(cancelled)
                require(chunk.offset == endOffset && chunk.bytes.isNotEmpty() && chunk.bytes.size <= MAX_TRANSFER_CHUNK)
                require(chunk.bytes.size.toLong() <= binding.offer.size - endOffset)
                endOffset += chunk.bytes.size
                offsets += endOffset
            }
            val nextPrefix = prefix.clone() as MessageDigest
            try {
                RandomAccessFile(stage, "rw").use {
                    check(it.length() == startOffset) { "Private stage changed while receiving" }
                    it.seek(startOffset)
                    for (chunk in chunks) {
                        checkCancellation(cancelled)
                        it.write(chunk.bytes)
                        nextPrefix.update(chunk.bytes)
                    }
                    checkCancellation(cancelled)
                    it.fd.sync()
                }
                checkCancellation(cancelled)
                checkpoint(copyJournal().put("next_offset", endOffset)
                    .put("prefix_sha256", snapshotHash(nextPrefix)))
                prefix = nextPrefix
                return offsets
            } catch (failure: Throwable) {
                poisoned = true
                throw failure
            }
        }

        fun finish(cancelled: () -> Boolean = { false }): SavedDocument = ioOperation { io ->
            val stop = { io.cancelled.get() || cancelled() }
            checkOpen()
            val uri = Uri.parse(destinationUri ?: error("Choose a new destination document first"))
            if (committed) return@ioOperation SavedDocument(uri.toString(), journal.getString("destination_name"))
            check(nextOffset == binding.offer.size) { "Transfer is incomplete" }
            check(hashFile(stage, binding.offer.size, stop).second == binding.offer.sha256) { "Received file checksum differs" }
            if (!pendingCommit) {
                requireEmptyDocument(uri, io)
                checkCancellation(stop)
                checkpoint(copyJournal().put("state", "commit_pending"))
                try {
                    // Append mode cannot truncate content added after the empty-document check.
                    // SAF has no atomic compare-and-write primitive; readback must still match.
                    val descriptor = io.track(resolver.openFileDescriptor(uri, "wa", io.signal)
                        ?: throw IOException("Document provider did not open the destination"))
                    io.track(ParcelFileDescriptor.AutoCloseOutputStream(descriptor)).use { output ->
                        val stat = runCatching { Os.fstat(descriptor.fileDescriptor) }.getOrNull()
                        val regular = stat != null && OsConstants.S_ISREG(stat.st_mode)
                        if (regular) check(stat.st_size == 0L) { "Destination is no longer empty" }
                        FileInputStream(stage).use { input ->
                            val buffer = ByteArray(MAX_TRANSFER_CHUNK)
                            while (true) {
                                checkCancellation(stop)
                                val count = input.read(buffer)
                                if (count < 0) break
                                check(count > 0)
                                output.write(buffer, 0, count)
                            }
                        }
                        output.flush()
                        if (regular) {
                            try { syncProviderDescriptor(descriptor.fileDescriptor) }
                            catch (error: ErrnoException) {
                                if (error.errno !in setOf(OsConstants.EINVAL, OsConstants.ENOSYS, OsConstants.EOPNOTSUPP)) throw error
                            }
                        }
                    }
                } catch (failure: Throwable) {
                    throw PendingDocumentCommitException(uri.toString(), failure)
                }
            }
            // Recovery from commit_pending is read-only. Never repeat the provider write.
            try {
                val actual = openInput(uri, io).use {
                    hashStream(it, binding.offer.size, stop)
                }
                check(actual.first == binding.offer.size && actual.second == binding.offer.sha256) {
                    "Destination readback does not match the offer"
                }
                val name = documentName(uri, io).ifBlank { journal.getString("destination_name") }
                checkpoint(copyJournal().put("state", "saved").put("destination_name", name))
                return@ioOperation SavedDocument(uri.toString(), name)
            } catch (failure: Throwable) {
                throw PendingDocumentCommitException(uri.toString(), failure)
            }
        }

        private fun checkOpen() { check(!closed && !poisoned) { "Close and reopen this transfer before continuing" } }
        private fun copyJournal(): JSONObject = JSONObject(journal.toString())
        private fun checkpoint(changed: JSONObject) {
            try { writeJournal(directory, changed); journal = changed }
            catch (failure: Throwable) { poisoned = true; throw failure }
        }
        override fun close() { if (!closed) { closed = true; lock.close() } }
    }

    private fun documentName(uri: Uri, io: OwnedIo): String = resolver.query(uri,
        arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null, io.signal)?.let(io::track)?.use { cursor ->
        if (cursor.moveToFirst() && !cursor.isNull(0)) cursor.getString(0) else ""
    }.orEmpty()

    private fun requireEmptyDocument(uri: Uri, io: OwnedIo) {
        openInput(uri, io).use {
            check(it.read() == -1) { "The selected document is not empty; it will not be overwritten" }
        }
    }

    private fun persistGrantIfOffered(uri: Uri, flags: Int, needed: Int) {
        require(flags and needed == needed) { "The document selection must grant the requested read/write access" }
        if (flags and Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION != 0) {
            resolver.takePersistableUriPermission(uri, flags and needed)
        }
    }

    private fun openInput(uri: Uri, io: OwnedIo): java.io.InputStream {
        val descriptor = io.track(resolver.openAssetFileDescriptor(uri, "r", io.signal)
            ?: throw IOException("Document stream unavailable"))
        return io.track(descriptor.createInputStream())
    }

    private inner class OwnedIo {
        val signal = CancellationSignal()
        val cancelled = AtomicBoolean(false)
        private val handles = linkedSetOf<Closeable>()

        fun <T : Closeable> track(handle: T): T {
            synchronized(ioMonitor) {
                if (!cancelled.get()) { handles += handle; return handle }
            }
            handle.close()
            throw CancellationException("Transfer I/O cancelled")
        }

        fun closeOwned() {
            val snapshot = synchronized(ioMonitor) { handles.toList().asReversed() }
            var failure: Throwable? = null
            for (handle in snapshot) try { handle.close() } catch (error: Throwable) {
                if (failure == null) failure = error else failure.addSuppressed(error)
            }
            failure?.let { throw it }
        }
    }

    private fun <T> ioOperation(action: (OwnedIo) -> T): T {
        val operation = synchronized(ioMonitor) {
            check(activeIo == null) { "Transfer storage requires one serial I/O owner" }
            OwnedIo().also { activeIo = it }
        }
        var failure: Throwable? = null
        try { return action(operation) }
        catch (error: Throwable) { failure = error; throw error }
        finally {
            try { operation.closeOwned() }
            catch (error: Throwable) { if (failure == null) throw error else failure.addSuppressed(error) }
            finally { synchronized(ioMonitor) { check(activeIo === operation); activeIo = null } }
        }
    }
}

private class PrivateLock(directory: File) : Closeable {
    private val channel: FileChannel
    private val lock: FileLock
    init {
        val file = File(directory, "owner.lock")
        check(!Files.isSymbolicLink(file.toPath()))
        channel = FileChannel.open(file.toPath(), StandardOpenOption.CREATE, StandardOpenOption.WRITE)
        try { lock = channel.tryLock() ?: error("This transfer already has an owner") }
        catch (failure: Throwable) { channel.close(); throw failure }
    }
    override fun close() { try { lock.release() } finally { channel.close() } }
}

private fun privateDirectory(directory: File) {
    check(!Files.isSymbolicLink(directory.toPath()))
    if (!directory.isDirectory) {
        val parent = requireNotNull(directory.parentFile)
        if (!parent.isDirectory) privateDirectory(parent)
        check(directory.mkdir() || directory.isDirectory) { "Cannot create private transfer storage" }
    }
    syncPrivateDirectory(directory)
        directory.parentFile?.let { syncPrivateDirectory(it) }
}
private fun requirePrivateFile(file: File) {
    check(Files.isRegularFile(file.toPath(), LinkOption.NOFOLLOW_LINKS)) { "Private transfer file is unavailable" }
}
private fun requireDocumentUri(uri: Uri) {
    require(uri.scheme == "content" && !uri.authority.isNullOrBlank()) { "Choose a document through the system picker" }
}
private fun checkCancellation(cancelled: () -> Boolean) { if (cancelled()) throw CancellationException("Transfer cancelled") }
private fun hex(bytes: ByteArray): String = bytes.joinToString("") { "%02x".format(it.toInt() and 255) }
private fun snapshotHash(digest: MessageDigest): String = hex((digest.clone() as MessageDigest).digest())
private fun JSONObject.optionalString(name: String): String? = if (isNull(name)) null else getString(name)
private fun readJournal(file: File): JSONObject {
    requirePrivateFile(file)
    check(file.length() in 1..16384) { "Invalid private transfer journal" }
    return JSONObject(file.readText(Charsets.UTF_8))
}
private fun writeJournal(directory: File, journal: JSONObject) {
    val bytes = journal.toString().toByteArray(Charsets.UTF_8)
    require(bytes.size <= 16384)
    val pending = File(directory, "journal.next")
    check(!Files.isSymbolicLink(pending.toPath()))
    FileOutputStream(pending).use { it.write(bytes); it.fd.sync() }
    Os.rename(pending.path, File(directory, "journal.json").path)
    syncPrivateDirectory(directory)
}
private fun hashPrefix(file: File, length: Long, cancelled: () -> Boolean): MessageDigest {
    val digest = MessageDigest.getInstance("SHA-256")
    FileInputStream(file).use { input ->
        val buffer = ByteArray(MAX_TRANSFER_CHUNK)
        var remaining = length
        while (remaining > 0) {
            checkCancellation(cancelled)
            val count = input.read(buffer, 0, minOf(buffer.size.toLong(), remaining).toInt())
            check(count > 0) { "Private checkpoint is truncated" }
            digest.update(buffer, 0, count)
            remaining -= count
        }
    }
    return digest
}
private fun hashFile(file: File, size: Long, cancelled: () -> Boolean): Pair<Long, String> {
    requirePrivateFile(file)
    check(file.length() == size) { "Private stage length differs" }
    return FileInputStream(file).use { hashStream(it, size, cancelled) }
}
private fun hashStream(input: java.io.InputStream, expectedSize: Long, cancelled: () -> Boolean): Pair<Long, String> {
    val digest = MessageDigest.getInstance("SHA-256")
    val buffer = ByteArray(MAX_TRANSFER_CHUNK)
    var total = 0L
    while (true) {
        checkCancellation(cancelled)
        val count = input.read(buffer)
        if (count < 0) break
        check(count > 0 && count.toLong() <= expectedSize - total) { "Readback size differs" }
        digest.update(buffer, 0, count)
        total += count
    }
    check(total == expectedSize) { "Readback is incomplete" }
    return total to hex(digest.digest())
}
