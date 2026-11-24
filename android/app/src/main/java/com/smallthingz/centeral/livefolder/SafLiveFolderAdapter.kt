package com.smallthingz.centeral.livefolder

import android.content.Context
import android.database.Cursor
import android.net.Uri
import android.os.OperationCanceledException
import android.provider.DocumentsContract
import android.system.ErrnoException
import android.system.Os
import android.system.OsConstants
import com.smallthingz.centeral.managedsync.SafRootAccess
import com.smallthingz.centeral.managedsync.ValidatedSafRoot
import java.io.IOException
import java.security.MessageDigest
import java.util.UUID

/** Implemented only by the future serialized export-reservation owner, never by a remote caller.
 * requireCurrent must match the original account/device/app, exact ResourceKey/public key, export
 * generation, retained root and the original admitted Foundation ticket. No implementation or
 * metadata-to-approval factory is supplied by this slice. Withdrawal throws SecurityException;
 * Provider output must fence again after I/O join, including the interval spent closing handles. */
internal interface SafLiveFolderLease {
    val root: ValidatedSafRoot
    fun requireCurrent(permit: SafLiveFolderPermit, operation: SafLiveFolderOperation)
}
internal interface SafLiveFolderPermit
internal sealed interface SafLiveFolderOperation {
    data class ListDirectory(val handle: String, val limit: Int = 32) : SafLiveFolderOperation
    data class Stat(val handle: String) : SafLiveFolderOperation
    data class Read(val handle: String, val offset: Long, val length: Int) : SafLiveFolderOperation
    data class OpenCopy(val handle: String) : SafLiveFolderOperation
    data class ReadCopy(val token: String, val offset: Long, val length: Int) : SafLiveFolderOperation
    data class FinishCopy(val token: String) : SafLiveFolderOperation
    data class CloseCopy(val token: String) : SafLiveFolderOperation
}
internal enum class SafLiveFolderProblem {
    Cancelled, AuthorityLost, ProviderFailure, IncompleteDirectory, LimitExceeded,
    InvalidMetadata, Changed, UnknownHandle, UnsupportedRange, NotAFile, NotADirectory,
}
internal data class SafLiveFolderEntry(val handle: String, val name: String, val directory: Boolean,
    val size: Long?, val modifiedMillis: Long?)
internal sealed interface SafLiveFolderResult {
    data class Directory(val entries: List<SafLiveFolderEntry>) : SafLiveFolderResult
    data class Metadata(val entry: SafLiveFolderEntry) : SafLiveFolderResult
    /** EOF is only a real zero-byte read, not equality with a queried size. Metadata is not a snapshot.
     * Partial bytes on read error carry failure and cannot be advertised as a complete range. */
    data class Bytes(val offset: Long, val data: ByteArray, val sha256: String, val eof: Boolean,
        val failure: SafLiveFolderProblem?) : SafLiveFolderResult
    data class Failed(val problem: SafLiveFolderProblem) : SafLiveFolderResult
}

/** Ordinary same-package READ-only ContentResolver I/O. No grant mutation, managed Sync attachment,
 * write operation, dispatcher or Provider output is implemented. Handles are opaque per lease. */
internal class SafLiveFolderAdapter(context: Context, private val lease: SafLiveFolderLease) {
    private val application = context.applicationContext
    private val resolver = application.contentResolver
    private val root = lease.root
    private val io = SafLiveFolderIo()
    private data class Document(val id: String, val name: String, val mime: String, val size: Long?, val modified: Long?) {
        val directory: Boolean get() = mime == DocumentsContract.Document.MIME_TYPE_DIR
    }
    private data class Item(val document: Document, val parent: String?)
    private val items = linkedMapOf<String, Item>()
    val rootHandle: String = UUID.randomUUID().toString()
    init {
        require(root.access == SafRootAccess.ReadOnly && root.callerPackage == application.packageName)
        require(root.treeUri.scheme == "content" && root.treeUri.authority == root.identity.authority)
        require(root.treeUri.query == null && root.treeUri.fragment == null && root.treeUri.pathSegments == listOf("tree", root.identity.documentId))
        require(root.documentUri == DocumentsContract.buildDocumentUriUsingTree(root.treeUri, root.identity.documentId))
        items[rootHandle] = Item(Document(root.identity.documentId, root.displayName, DocumentsContract.Document.MIME_TYPE_DIR, null, null), null)
    }

    fun start(permit: SafLiveFolderPermit, operation: SafLiveFolderOperation): SafLiveFolderIo.Request {
        when (operation) {
            is SafLiveFolderOperation.ListDirectory -> require(operation.limit in 1..32)
            is SafLiveFolderOperation.Read -> require(operation.offset >= 0 && operation.length in 1..262_144 && operation.offset <= Long.MAX_VALUE - operation.length)
            is SafLiveFolderOperation.Stat -> Unit
            else -> error("Copy operations require the original retained Copy owner")
        }
        return io.start { scope ->
            try {
                fence(scope, permit, operation)
                val result = when (operation) {
                    is SafLiveFolderOperation.ListDirectory -> list(scope, permit, operation)
                    is SafLiveFolderOperation.Stat -> {
                        val item = current(scope, permit, operation, operation.handle)
                        SafLiveFolderResult.Metadata(entry(operation.handle, item.document))
                    }
                    is SafLiveFolderOperation.Read -> read(scope, permit, operation)
                    else -> error("Copy operations require the original retained Copy owner")
                }
                fence(scope, permit, operation)
                result
            } catch (failure: Problem) { SafLiveFolderResult.Failed(failure.problem) }
        }
    }
    /** Coordinator must retain the reservation until this request joins AND Provider output/session
     * owners settle. No persisted READ release or registry settlement occurs here. */
    fun stop(): SafLiveFolderIo.Request? = io.stop()

    internal class Problem(val problem: SafLiveFolderProblem) : IllegalStateException()
    private fun fail(problem: SafLiveFolderProblem): Nothing = throw Problem(problem)
    private fun fence(scope: SafLiveFolderIo.Scope, permit: SafLiveFolderPermit, operation: SafLiveFolderOperation) {
        scope.check()
        lease.requireCurrent(permit, operation)
        val permission = resolver.persistedUriPermissions.any { it.uri == root.treeUri && it.isReadPermission }
        if (!permission) throw SecurityException("The original retained READ grant is unavailable")
        scope.check()
    }
    internal data class CopyObservation(val id: String, val name: String, val mime: String,
        val size: Long?, val modified: Long?)
    internal fun copyObservation(scope: SafLiveFolderIo.Scope, permit: SafLiveFolderPermit,
        operation: SafLiveFolderOperation, handle: String): CopyObservation {
        val item = current(scope, permit, operation, handle)
        if (item.document.directory) fail(SafLiveFolderProblem.NotAFile)
        val doc = item.document
        return CopyObservation(doc.id, doc.name, doc.mime, doc.size, doc.modified)
    }
    internal fun copyFence(scope: SafLiveFolderIo.Scope, permit: SafLiveFolderPermit,
        operation: SafLiveFolderOperation) = fence(scope, permit, operation)
    internal fun openCopyDescriptor(scope: SafLiveFolderIo.Scope, permit: SafLiveFolderPermit,
        operation: SafLiveFolderOperation, handle: String, retain: (android.os.ParcelFileDescriptor) -> Unit) {
        val item = current(scope, permit, operation, handle)
        if (item.document.directory) fail(SafLiveFolderProblem.NotAFile)
        fence(scope, permit, operation)
        val descriptor = resolver.openFileDescriptor(uri(item.document.id), "r", scope.signal)
            ?: fail(SafLiveFolderProblem.ProviderFailure)
        retain(descriptor) // Original Copy owner retains even a cancelled open's late descriptor.
        fence(scope, permit, operation)
    }
    private fun uri(id: String): Uri = DocumentsContract.buildDocumentUriUsingTree(root.treeUri, id)
    private fun entry(handle: String, doc: Document) = SafLiveFolderEntry(handle, doc.name, doc.directory, if (doc.directory) null else doc.size, doc.modified)
    private fun matches(a: Document, b: Document): Boolean = a.id == b.id && a.name == b.name && a.mime == b.mime &&
        (a.directory || (a.size == b.size && a.modified == b.modified))

    private fun current(scope: SafLiveFolderIo.Scope, permit: SafLiveFolderPermit, operation: SafLiveFolderOperation,
        handle: String, depth: Int = 0): Item {
        if (depth > 16) fail(SafLiveFolderProblem.LimitExceeded)
        val item = items[handle] ?: fail(SafLiveFolderProblem.UnknownHandle)
        if (item.parent != null) {
            val parent = current(scope, permit, operation, item.parent, depth + 1)
            val children = children(scope, permit, operation, parent.document.id, 32)
            val child = children.singleOrNull { it.id == item.document.id } ?: fail(SafLiveFolderProblem.Changed)
            if (!matches(item.document, child)) fail(SafLiveFolderProblem.Changed)
        }
        fence(scope, permit, operation)
        val rows = query(uri(item.document.id), scope, 1)
        val observed = rows.singleOrNull() ?: fail(SafLiveFolderProblem.InvalidMetadata)
        if (!matches(item.document, observed)) fail(SafLiveFolderProblem.Changed)
        fence(scope, permit, operation)
        return item
    }
    private fun children(scope: SafLiveFolderIo.Scope, permit: SafLiveFolderPermit, operation: SafLiveFolderOperation,
        id: String, limit: Int): List<Document> {
        fence(scope, permit, operation)
        val rows = query(DocumentsContract.buildChildDocumentsUriUsingTree(root.treeUri, id), scope, limit)
        if (rows.map { it.id }.toSet().size != rows.size || rows.map { it.name }.toSet().size != rows.size || rows.any { it.id == id })
            fail(SafLiveFolderProblem.InvalidMetadata)
        fence(scope, permit, operation)
        return rows
    }
    private fun list(scope: SafLiveFolderIo.Scope, permit: SafLiveFolderPermit, operation: SafLiveFolderOperation.ListDirectory): SafLiveFolderResult {
        val item = current(scope, permit, operation, operation.handle)
        if (!item.document.directory) fail(SafLiveFolderProblem.NotADirectory)
        val rows = children(scope, permit, operation, item.document.id, operation.limit)
        val ancestorIds = mutableSetOf<String>()
        var cursor: String? = operation.handle
        while (cursor != null) {
            val ancestor = items.getValue(cursor)
            if (!ancestorIds.add(ancestor.document.id) || ancestorIds.size > 17) fail(SafLiveFolderProblem.InvalidMetadata)
            cursor = ancestor.parent
        }
        if (rows.any { it.id in ancestorIds }) fail(SafLiveFolderProblem.InvalidMetadata)
        // No partial page or handles escape a failed/error/loading cursor or a withdrawn lease.
        val pending = linkedMapOf<String, Item>()
        val entries = rows.map { doc ->
            val existing = items.entries.singleOrNull { it.value.parent == operation.handle && it.value.document.id == doc.id }
            if (existing != null && !matches(existing.value.document, doc)) fail(SafLiveFolderProblem.Changed)
            val handle = existing?.key ?: UUID.randomUUID().toString()
            if (existing == null) pending[handle] = Item(doc, operation.handle)
            entry(handle, doc)
        }
        if (items.size + pending.size > 64) fail(SafLiveFolderProblem.LimitExceeded)
        fence(scope, permit, operation)
        items.putAll(pending)
        return SafLiveFolderResult.Directory(entries)
    }

    @Suppress("DEPRECATION")
    private fun complete(cursor: Cursor) {
        val extras = cursor.extras
        if (extras.containsKey(DocumentsContract.EXTRA_LOADING)) {
            val loading = extras.get(DocumentsContract.EXTRA_LOADING)
            if (loading !is Boolean || loading) fail(SafLiveFolderProblem.IncompleteDirectory)
        }
        if (extras.containsKey(DocumentsContract.EXTRA_ERROR)) fail(SafLiveFolderProblem.IncompleteDirectory)
    }
    private fun query(uri: Uri, scope: SafLiveFolderIo.Scope, limit: Int): List<Document> {
        val projection = arrayOf(DocumentsContract.Document.COLUMN_DOCUMENT_ID, DocumentsContract.Document.COLUMN_DISPLAY_NAME,
            DocumentsContract.Document.COLUMN_MIME_TYPE, DocumentsContract.Document.COLUMN_SIZE,
            DocumentsContract.Document.COLUMN_LAST_MODIFIED, DocumentsContract.Document.COLUMN_FLAGS)
        val cursor = scope.track(resolver.query(uri, projection, null, null, null, scope.signal)
            ?: fail(SafLiveFolderProblem.ProviderFailure))
        // Cursor is retained by the I/O scope through actual join, including exceptional paths.
        complete(cursor)
        val rows = mutableListOf<Document>()
        while (cursor.moveToNext()) {
            scope.check()
            if (rows.size == limit) fail(SafLiveFolderProblem.LimitExceeded)
            fun string(column: String): String {
                val index = cursor.getColumnIndexOrThrow(column)
                if (cursor.getType(index) != Cursor.FIELD_TYPE_STRING) fail(SafLiveFolderProblem.InvalidMetadata)
                return cursor.getString(index)
            }
            fun number(column: String): Long? {
                val index = cursor.getColumnIndexOrThrow(column)
                if (cursor.isNull(index)) return null
                if (cursor.getType(index) != Cursor.FIELD_TYPE_INTEGER) fail(SafLiveFolderProblem.InvalidMetadata)
                return cursor.getLong(index).also { if (it < 0) fail(SafLiveFolderProblem.InvalidMetadata) }
            }
            val id = string(DocumentsContract.Document.COLUMN_DOCUMENT_ID)
            val name = string(DocumentsContract.Document.COLUMN_DISPLAY_NAME)
            val mime = string(DocumentsContract.Document.COLUMN_MIME_TYPE)
            val flags = number(DocumentsContract.Document.COLUMN_FLAGS) ?: fail(SafLiveFolderProblem.InvalidMetadata)
            if (id.isEmpty() || id.length > 4096 || name.isBlank() || name.toByteArray(Charsets.UTF_8).size > 255 ||
                name.toByteArray(Charsets.UTF_8).toString(Charsets.UTF_8) != name || name.any { Character.isISOControl(it) } || mime.isBlank() || mime.length > 256 ||
                name.any { it == '/' || it == '\\' || it == '\u0000' } || name in setOf(".", "..") ||
                flags and DocumentsContract.Document.FLAG_VIRTUAL_DOCUMENT.toLong() != 0L) fail(SafLiveFolderProblem.InvalidMetadata)
            rows += Document(id, name, mime, number(DocumentsContract.Document.COLUMN_SIZE), number(DocumentsContract.Document.COLUMN_LAST_MODIFIED))
        }
        complete(cursor)
        scope.check()
        return rows
    }
    private fun read(scope: SafLiveFolderIo.Scope, permit: SafLiveFolderPermit, operation: SafLiveFolderOperation.Read): SafLiveFolderResult {
        val item = current(scope, permit, operation, operation.handle)
        if (item.document.directory) fail(SafLiveFolderProblem.NotAFile)
        fence(scope, permit, operation)
        val descriptor = scope.track(resolver.openFileDescriptor(uri(item.document.id), "r", scope.signal)
            ?: fail(SafLiveFolderProblem.ProviderFailure))
        try {
            if (Os.lseek(descriptor.fileDescriptor, operation.offset, OsConstants.SEEK_SET) != operation.offset)
                fail(SafLiveFolderProblem.UnsupportedRange)
        } catch (error: ErrnoException) {
            if (error.errno != OsConstants.ESPIPE || operation.offset != 0L) fail(SafLiveFolderProblem.UnsupportedRange)
        }
        val bytes = ByteArray(operation.length)
        var count = 0
        var eof = false
        var failure: SafLiveFolderProblem? = null
        while (count < bytes.size) {
            fence(scope, permit, operation)
            try {
                val amount = Os.read(descriptor.fileDescriptor, bytes, count, minOf(8192, bytes.size - count))
                if (amount == 0) {
                    // Reliable providers can report failure after returning partial stream bytes.
                    descriptor.checkError()
                    eof = true
                    break
                }
                if (amount < 0) fail(SafLiveFolderProblem.ProviderFailure)
                count += amount
            } catch (error: ErrnoException) {
                if (error.errno == OsConstants.EINTR) { scope.check(); continue }
                failure = SafLiveFolderProblem.ProviderFailure
                break
            } catch (_: IOException) {
                failure = SafLiveFolderProblem.ProviderFailure
                break
            }
        }
        // A provider can change content without changing metadata: no atomic snapshot claim.
        current(scope, permit, operation, operation.handle)
        fence(scope, permit, operation)
        val actual = bytes.copyOf(count)
        val digest = MessageDigest.getInstance("SHA-256").digest(actual).joinToString("") { "%02x".format(it.toInt() and 255) }
        return SafLiveFolderResult.Bytes(operation.offset, actual, digest, eof, failure)
    }
}
