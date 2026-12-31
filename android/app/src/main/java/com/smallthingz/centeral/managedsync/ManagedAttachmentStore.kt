package com.smallthingz.centeral.managedsync

import android.content.Context
import android.database.sqlite.SQLiteDatabase
import android.net.Uri
import android.provider.DocumentsContract
import android.system.Os
import android.system.OsConstants
import java.io.File
import java.io.FileOutputStream
import java.nio.channels.FileLock
import java.nio.channels.OverlappingFileLockException
import java.nio.file.Files
import java.nio.file.LinkOption
import java.util.Collections
import org.json.JSONObject

/** Local intentions are not native approval or permission to execute a job. */
internal enum class ManagedLocalPhase(val wire: String) {
    ApprovalPending("approval_pending"), Active("active"), Paused("paused"),
    Stopping("stopping"), NeedsReview("needs_review");
    companion object { fun parse(value: String) = entries.singleOrNull { it.wire == value }
        ?: error("Unknown application folder state") }
}

/** Every retained row owns its root, including uncertain approval and incomplete cleanup. */
internal data class ManagedAttachment(
    val attachmentId: String,
    val request: ManagedSyncRequestRecord,
    val treeUri: String,
    val localName: String,
    val mode: ManagedSyncMode,
    val phase: ManagedLocalPhase,
    val version: Long,
    val lastSyncError: String? = null,
    val lastCompletedSyncMs: Long? = null,
) {
    init {
        require(attachmentId.length == 32 && attachmentId.all { it in '0'..'9' || it in 'a'..'f' })
        require(version > 0 && localName.isNotBlank() && localName.toByteArray(Charsets.UTF_8).size <= 240 &&
            localName.none(Char::isISOControl)) { "Invalid local application folder label or revision" }
        rootIdentity(treeUri)
        require(request.attachmentId == null || request.attachmentId == attachmentId)
        require(request.selectedMode == null || request.selectedMode == mode)
        require(lastSyncError == null || lastSyncError.toByteArray(Charsets.UTF_8).size <= 8192)
        require(lastCompletedSyncMs == null || lastCompletedSyncMs > 0)
        if (phase == ManagedLocalPhase.Active) {
            require(request.status == ManagedSyncStatus.Approved && request.attachmentId == attachmentId &&
                request.selectedMode == mode) { "Active local configuration requires the matching approved record" }
        }
    }
    fun toJson() = JSONObject().put("attachment_id", attachmentId).put("request", request.toJson())
        .put("tree_uri", treeUri).put("local_name", localName).put("mode", mode.wire)
        .put("phase", phase.wire).put("version", version).put("last_sync_error", lastSyncError ?: JSONObject.NULL)
        .put("last_completed_sync_ms", lastCompletedSyncMs ?: JSONObject.NULL)

    companion object {
        fun fromJson(value: JSONObject): ManagedAttachment {
            val originalKeys = setOf("attachment_id", "request", "tree_uri", "local_name",
                "mode", "phase", "version", "last_sync_error")
            val keys = value.keys().asSequence().toSet()
            require(keys == originalKeys || keys == originalKeys + "last_completed_sync_ms") { "Unknown application folder configuration" }
            val completed = if (value.isNull("last_completed_sync_ms")) null else value.get("last_completed_sync_ms").let {
                require(it is Long || it is Int) { "Invalid completed sync timestamp" }
                (it as Number).toLong()
            }
            val version = value.get("version")
            require(version is Long || version is Int)
            fun text(key: String): String = value.get(key).let { require(it is String); it }
            return ManagedAttachment(text("attachment_id"), ManagedSyncRequestRecord.fromJson(value.getJSONObject("request")),
                text("tree_uri"), text("local_name"), ManagedSyncMode.parse(text("mode")),
                ManagedLocalPhase.parse(text("phase")), (version as Number).toLong(),
                if (value.isNull("last_sync_error")) null else text("last_sync_error"), completed)
        }
        fun rootIdentity(value: String): Pair<String, String> {
            val uri = Uri.parse(value)
            require(uri.scheme == "content" && !uri.authority.isNullOrBlank() && '@' !in uri.authority!! &&
                uri.query == null && uri.fragment == null && DocumentsContract.isTreeUri(uri)) { "Invalid owned folder URI" }
            val id = DocumentsContract.getTreeDocumentId(uri)
            require(id.isNotEmpty())
            val tree = DocumentsContract.buildTreeDocumentUri(uri.authority, id)
            val document = DocumentsContract.buildDocumentUriUsingTree(tree, id)
            require(uri == tree || uri == document) { "A folder reservation must identify its selected root" }
            return uri.authority!! to id
        }
    }
}

/**
 * Centeral-owned data only. The process lock is retained for its lifetime, including failed opens.
 * Call mutation methods inside the shared native/managed root transaction, never from a picker callback directly.
 */
internal class ManagedAttachmentStore private constructor(
    private val app: Context,
    private val root: File,
    private val database: SQLiteDatabase,
    private val owner: Owner,
) {
    internal var afterCommitForTest: (() -> Unit)? = null
    @Synchronized fun snapshot(): List<ManagedAttachment> {
        requireOwner()
        val rows = mutableListOf<ManagedAttachment>()
        database.rawQuery("SELECT attachment_id, body FROM attachments ORDER BY attachment_id", null).use { cursor ->
            while (cursor.moveToNext()) {
                val row = ManagedAttachment.fromJson(JSONObject(cursor.getString(1)))
                check(row.attachmentId == cursor.getString(0)) { "Application folder identity changed" }
                rows += row
            }
        }
        check(rows.map { requestKey(it.request) }.distinct().size == rows.size) { "Duplicate application sync requests" }
        return Collections.unmodifiableList(rows)
    }

    @Synchronized fun find(attachmentId: String): ManagedAttachment? {
        requireOwner()
        database.rawQuery("SELECT body FROM attachments WHERE attachment_id=?", arrayOf(attachmentId)).use { cursor ->
            if (!cursor.moveToFirst()) return null
            val row = ManagedAttachment.fromJson(JSONObject(cursor.getString(0)))
            check(row.attachmentId == attachmentId) { "Application folder identity changed" }
            return row
        }
    }

    /** Persist before native approve. A failed/unknown approval keeps this exact reservation. */
    @Synchronized fun reserve(row: ManagedAttachment) {
        require(row.version == 1L && row.phase == ManagedLocalPhase.ApprovalPending &&
            row.request.status == ManagedSyncStatus.Pending && row.request.attachmentId == null &&
            row.request.selectedMode == null && row.lastCompletedSyncMs == null)
        transaction {
            val current = snapshot()
            check(current.none { it.attachmentId == row.attachmentId || requestKey(it.request) == requestKey(row.request) }) {
                "This application request already has a local reservation"
            }
            check(current.none { ManagedAttachment.rootIdentity(it.treeUri) == ManagedAttachment.rootIdentity(row.treeUri) }) {
                "This folder is already reserved"
            }
            database.execSQL("INSERT INTO attachments(attachment_id, body) VALUES(?, ?)",
                arrayOf(row.attachmentId, row.toJson().toString()))
        }
    }

    /** A matching native reply may advance metadata, but cannot silently rebind the folder or request. */
    @Synchronized fun update(expected: ManagedAttachment, next: ManagedAttachment) {
        require(expected.version < Long.MAX_VALUE && next.version == expected.version + 1)
        require(next.attachmentId == expected.attachmentId && next.treeUri == expected.treeUri &&
            next.localName == expected.localName && next.mode == expected.mode &&
            requestKey(next.request) == requestKey(expected.request) && next.request.intent == expected.request.intent &&
            next.request.revision >= expected.request.revision) { "Application folder binding changed" }
        require(next.request.revision != expected.request.revision || next.request == expected.request) {
            "The same native revision cannot describe a different approval"
        }
        require(expected.request.attachmentId == null || next.request.attachmentId == expected.request.attachmentId)
        require(expected.request.selectedMode == null || next.request.selectedMode == expected.request.selectedMode)
        transaction {
            check(find(expected.attachmentId) == expected) {
                "The application folder changed; refresh before continuing"
            }
            database.execSQL("UPDATE attachments SET body=? WHERE attachment_id=?",
                arrayOf(next.toJson().toString(), next.attachmentId))
        }
    }

    // Removal is deliberately not inferred from a server status. The runtime must first prove
    // native cycle acknowledgement and actual local worker/journal closure; no such proof is a Boolean UI flag.
    @Synchronized fun requireCurrentOwner() = requireOwner()

    @Synchronized fun cycle(attachmentId: String): ManagedCycleReceipt? {
        requireOwner()
        database.rawQuery("SELECT body FROM cycles WHERE attachment_id=?", arrayOf(attachmentId)).use { cursor ->
            if (!cursor.moveToFirst()) return null
            val receipt = ManagedCycleReceipt.fromJson(JSONObject(cursor.getString(0)))
            check(receipt.attachmentId == attachmentId && !cursor.moveToNext())
            return receipt
        }
    }

    /** Call before any local engine effect; native begin already persisted the same nonce. */
    @Synchronized fun retainCycle(expected: ManagedAttachment, receipt: ManagedCycleReceipt) {
        require(receipt.attachmentId == expected.attachmentId && receipt.appId == expected.request.appId &&
            receipt.operationId == expected.request.operationId && receipt.account == expected.request.intent.expectedAccount &&
            receipt.approvalRevision <= expected.request.revision && receipt.selectedMode == expected.mode)
        transaction {
            check(find(expected.attachmentId) == expected)
            check(pendingAcknowledgement(expected.attachmentId) == null) { "The previous completion acknowledgement is unresolved" }
            val previous = cycle(expected.attachmentId)
            check(previous == null || previous == receipt) { "A previous folder cycle still needs recovery" }
            if (previous == null) database.execSQL("INSERT INTO cycles(attachment_id, body) VALUES(?, ?)",
                arrayOf(expected.attachmentId, receipt.toJson().toString()))
        }
    }

    /** Only after the actual local join and matching native finish acknowledgement. */
    @Synchronized fun acknowledgeCycle(receipt: ManagedCycleReceipt) {
        transaction {
            check(cycle(receipt.attachmentId) == receipt) { "The retained folder cycle changed" }
            check(pendingAcknowledgement(receipt.attachmentId) == null)
            database.execSQL("INSERT INTO acknowledgements(attachment_id, body) VALUES(?, ?)",
                arrayOf(receipt.attachmentId, receipt.toJson().toString()))
            database.execSQL("DELETE FROM cycles WHERE attachment_id=?", arrayOf(receipt.attachmentId))
        }
    }

    @Synchronized fun pendingAcknowledgement(attachmentId: String): ManagedCycleReceipt? {
        requireOwner()
        database.rawQuery("SELECT body FROM acknowledgements WHERE attachment_id=?", arrayOf(attachmentId)).use { cursor ->
            if (!cursor.moveToFirst()) return null
            val receipt = ManagedCycleReceipt.fromJson(JSONObject(cursor.getString(0)))
            check(receipt.attachmentId == attachmentId && !cursor.moveToNext())
            return receipt
        }
    }

    /** Exact durable native acknowledgement or queried acknowledged=true is required by the caller. */
    @Synchronized fun clearAcknowledged(receipt: ManagedCycleReceipt) {
        transaction {
            check(pendingAcknowledgement(receipt.attachmentId) == receipt && cycle(receipt.attachmentId) == null)
            database.execSQL("DELETE FROM acknowledgements WHERE attachment_id=?", arrayOf(receipt.attachmentId))
        }
    }

    /** Called by the serialized root backend after its exact worker/local-state closure proof. */
    @Synchronized fun removeStopped(expected: ManagedAttachment) {
        require(expected.request.status == ManagedSyncStatus.Stopped || expected.request.isUnapprovedTerminal())
        transaction {
            check(find(expected.attachmentId) == expected)
            check(cycle(expected.attachmentId) == null && pendingAcknowledgement(expected.attachmentId) == null) {
                "Folder cycle cleanup is not acknowledged"
            }
            database.execSQL("DELETE FROM attachments WHERE attachment_id=?", arrayOf(expected.attachmentId))
        }
    }

    private fun requireOwner() {
        check(owner.lock.isValid && database.isOpen) { "Application folder store ownership was lost" }
        directory(root)
        database.rawQuery("SELECT package_name, schema_version FROM owner", null).use { cursor ->
            check(cursor.moveToFirst() && cursor.getString(0) == app.packageName && cursor.getInt(1) == 1 &&
                !cursor.moveToNext()) { "Application folder store belongs to another owner" }
        }
    }
    private fun transaction(block: () -> Unit) {
        requireOwner()
        database.beginTransaction()
        var committed = false
        try { block(); database.setTransactionSuccessful(); committed = true } finally { database.endTransaction() }
        if (committed) afterCommitForTest?.invoke()
    }

    companion object {
        private const val DIRECTORY = "centeral-managed-folders-v1"
        private val monitor = Any()
        private val owners = mutableMapOf<String, Owner>()
        private val stores = mutableMapOf<String, ManagedAttachmentStore>()

        fun open(context: Context): ManagedAttachmentStore = synchronized(monitor) {
            val app = checkNotNull(context.applicationContext)
            // This is the main app's internal feature, not an exported app-ID constructor.
            require(app.packageName in setOf("com.smallthingz.centeral", "com.smallthingz.centeral.qa"))
            val parent = app.noBackupFilesDir
            directory(parent)
            val root = File(parent, DIRECTORY)
            val key = root.canonicalPath + "|" + app.packageName
            stores[key]?.let { it.requireCurrentOwner(); return@synchronized it }
            val lockFile = File(parent, "$DIRECTORY.lock")
            regularOrAbsent(lockFile)
            val owner = owners.getOrPut(key) {
                val output = FileOutputStream(lockFile, true)
                try {
                    val lock = try { output.channel.tryLock() } catch (_: OverlappingFileLockException) { null }
                    Owner(output, checkNotNull(lock) { "Application folder storage is owned by another process" })
                } catch (failure: Throwable) {
                    try { output.close() } catch (close: Throwable) { failure.addSuppressed(close) }
                    throw failure
                }
            }
            check(owner.lock.isValid)
            if (!Files.exists(root.toPath(), LinkOption.NOFOLLOW_LINKS)) {
                check(root.mkdir()) { "Cannot create application folder storage" }
                syncDirectory(parent)
            }
            directory(root)
            val file = File(root, "attachments.sqlite")
            regularOrAbsent(file)
            val fresh = !file.exists()
            if (fresh) check(checkNotNull(root.list()).isEmpty()) { "Unmarked application folder storage was retained" }
            val database = SQLiteDatabase.openDatabase(file.path, null,
                SQLiteDatabase.OPEN_READWRITE or SQLiteDatabase.CREATE_IF_NECESSARY)
            try {
                database.execSQL("PRAGMA synchronous=FULL")
                if (fresh) {
                    database.beginTransaction()
                    try {
                        database.execSQL("CREATE TABLE owner(package_name TEXT NOT NULL, schema_version INTEGER NOT NULL)")
                        database.execSQL("CREATE TABLE attachments(attachment_id TEXT PRIMARY KEY NOT NULL, body TEXT NOT NULL)")
                        database.execSQL("CREATE TABLE cycles(attachment_id TEXT PRIMARY KEY NOT NULL, body TEXT NOT NULL)")
                        database.execSQL("CREATE TABLE acknowledgements(attachment_id TEXT PRIMARY KEY NOT NULL, body TEXT NOT NULL)")
                        database.execSQL("INSERT INTO owner VALUES(?, 1)", arrayOf(app.packageName))
                        database.setTransactionSuccessful()
                    } finally { database.endTransaction() }
                    syncDirectory(root)
                }
                ManagedAttachmentStore(app, root, database, owner).also {
                    it.snapshot()
                    stores[key] = it
                }
            } catch (failure: Throwable) {
                try { database.close() } catch (close: Throwable) { failure.addSuppressed(close) }
                throw failure
            }
        }

        private fun requestKey(request: ManagedSyncRequestRecord) =
            listOf(request.appId, request.intent.expectedAccount, request.operationId.namespace, request.operationId.sequence.toString())
        private fun directory(file: File) = check(OsConstants.S_ISDIR(Os.lstat(file.path).st_mode)) { "Storage is not a plain directory" }
        private fun regularOrAbsent(file: File) {
            if (Files.exists(file.toPath(), LinkOption.NOFOLLOW_LINKS)) {
                check(OsConstants.S_ISREG(Os.lstat(file.path).st_mode)) { "Storage is not a plain file" }
            }
        }
        private fun syncDirectory(file: File) {
            val fd = Os.open(file.path, OsConstants.O_RDONLY, 0)
            try { check(OsConstants.S_ISDIR(Os.fstat(fd).st_mode)); Os.fsync(fd) } finally { Os.close(fd) }
        }
    }
    private class Owner(val output: FileOutputStream, val lock: FileLock)
}

internal fun ManagedSyncRequestRecord.isUnapprovedTerminal() =
    status in setOf(ManagedSyncStatus.Declined, ManagedSyncStatus.Cancelled) && attachmentId == null && selectedMode == null
