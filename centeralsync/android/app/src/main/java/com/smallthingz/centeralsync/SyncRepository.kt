package com.smallthingz.centeralsync

import android.content.Context
import android.net.Uri
import android.provider.DocumentsContract
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import org.json.JSONArray
import org.json.JSONObject
import java.security.MessageDigest
import java.nio.ByteBuffer
import java.nio.charset.CodingErrorAction
import java.io.File
import java.io.InputStream
import java.io.DataInputStream
import java.io.InputStreamReader
import java.util.UUID
import java.util.Locale
import java.text.Normalizer

data class SyncSet(
    val id: String,
    val name: String,
    val treeUri: String,
    val groupIds: Set<String>,
    val lastSyncMs: Long = 0,
)

data class Group(val id: String, val name: String)
data class AvailableSet(val id: String, val name: String)
data class SyncReport(var uploaded: Int = 0, var downloaded: Int = 0, var conflicts: Int = 0)

internal data class Entry(
    val hash: String,
    val size: Long,
    val modifiedMs: Long,
    val deleted: Boolean,
    val origin: String,
    val chunks: Int,
    val objectKey: String? = null,
)

internal const val CHUNK_SIZE = 32 * 1024

internal data class Document(val uri: Uri, val path: String, val modifiedMs: Long)
internal data class Fingerprint(val hash: String, val size: Long)

class SyncRepository(private val context: Context) {
    companion object {
        // Activity and WorkManager share this owner, including newly created instances.
        private val operationMutex = Mutex()
        private val operationBusy = MutableStateFlow(false)
    }

    private val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
    private val client = CenteralClient(context.contentResolver)
    private val origin = synchronized(operationMutex) {
        prefs.getString("origin", null) ?: UUID.randomUUID().toString().also {
            commitChecked(prefs.edit().putString("origin", it), listOf("origin"), "Cannot save device identity")
        }
    }

    fun sets(): List<SyncSet> = parseSets(prefs.getString("sets", "[]") ?: "[]")
    val busy = operationBusy.asStateFlow()

    fun lastError(): String? = prefs.getString("last_error", null)
    fun lastInfo(): String? = prefs.getString("last_info", null)

    fun observeChanges(listener: android.content.SharedPreferences.OnSharedPreferenceChangeListener) {
        prefs.registerOnSharedPreferenceChangeListener(listener)
    }

    fun stopObserving(listener: android.content.SharedPreferences.OnSharedPreferenceChangeListener) {
        prefs.unregisterOnSharedPreferenceChangeListener(listener)
    }

    private suspend fun <T> owned(block: suspend () -> T): T = withContext(Dispatchers.IO) {
        operationMutex.withLock {
            operationBusy.value = true
            try {
                block()
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (failure: Exception) {
                try {
                    commitChecked(prefs.edit().putString("last_error", failure.message ?: failure.toString()),
                        listOf("last_error"), "Cannot save sync error")
                } catch (persistenceFailure: Exception) { failure.addSuppressed(persistenceFailure) }
                throw failure
            } finally {
                operationBusy.value = false
            }
        }
    }

    suspend fun groups(): List<Group> = owned {
        client.registerApp()
        client.groups().objects().map {
            Group(it.getString("id"), it.getString("name"))
        }
    }

    suspend fun availableSets(): List<AvailableSet> = owned {
        client.registerApp()
        val attached = sets().map { it.id }.toSet()
        client.listResources().objects().mapNotNull { resource ->
            val metadata = resource.optJSONObject("metadata") ?: return@mapNotNull null
            val id = metadata.optString("centeralsync.set_id")
            if (!validSetId(id) || id in attached) null else AvailableSet(
                id,
                metadata.optString("centeralsync.name", "Shared folder"),
            )
        }.distinctBy { it.id }
    }

    suspend fun add(tree: Uri, name: String, groups: Set<String>, available: AvailableSet? = null): SyncSet = owned {
        available?.let { require(validSetId(it.id)) { "Invalid sync folder identity" } }
        sets().firstOrNull { it.treeUri == tree.toString() || it.id == available?.id }?.let {
            require(available == null || it.id == available.id) { "This folder belongs to another sync space" }
            return@owned it
        }
        context.contentResolver.takePersistableUriPermission(
            tree,
            android.content.Intent.FLAG_GRANT_READ_URI_PERMISSION or
                android.content.Intent.FLAG_GRANT_WRITE_URI_PERMISSION,
        )
        val set = SyncSet(
            available?.id ?: UUID.randomUUID().toString().replace("-", ""),
            name.trim().ifBlank { available?.name ?: "Sync ${UUID.randomUUID().toString().take(6)}" },
            tree.toString(),
            groups,
        )
        saveSets(sets() + set)
        set
    }

    suspend fun remove(id: String) = owned {
        require(validSetId(id)) { "Invalid sync folder identity" }
        recoverReplacement()
        saveSets(sets().filterNot { it.id == id })
        commitChecked(prefs.edit().remove("manifest.$id"), listOf("manifest.$id"), "Cannot remove folder state")
    }

    suspend fun syncAll(): SyncReport = owned {
        sets().fold(SyncReport()) { total, set ->
            val current = syncOwned(set)
            total.uploaded += current.uploaded
            total.downloaded += current.downloaded
            total.conflicts += current.conflicts
            total
        }
    }

    suspend fun sync(set: SyncSet): SyncReport = owned {
        val current = sets().firstOrNull { it.id == set.id } ?: error("Sync folder was removed")
        syncOwned(current)
    }

    private suspend fun syncOwned(set: SyncSet): SyncReport {
        require(validSetId(set.id)) { "Invalid sync folder identity" }
        recoverReplacement()
        val base = parseManifest(prefs.getString("manifest.${set.id}", "{}") ?: "{}")
        client.registerApp()
        val filesId = "sync/${set.id}/files"
        val manifestId = "sync/${set.id}/manifest"
        val entriesId = "sync/${set.id}/entries"
        val metadata = JSONObject().apply {
            put("centeralsync.set_id", set.id)
            put("centeralsync.name", set.name)
            put("centeralsync.alpha", "true")
        }
        client.registerResource(filesId, "${set.name} files", "hyperdrive", metadata)
        client.registerResource(manifestId, "${set.name} manifest", "key_value", metadata)
        client.registerResource(entriesId, "${set.name} changes", "append_only_log", metadata)
        val remote = readRemoteEntries(manifestId, entriesId)
        val documents = scanTree(Uri.parse(set.treeUri))
        val local = documents.associate { document ->
            currentCoroutineContext().ensureActive()
            val fingerprint = fingerprintDocument(document.uri)
            val hash = fingerprint.hash
            val previous = base[document.path]
            val unchanged = previous != null && !previous.deleted && previous.hash == hash && previous.size == fingerprint.size
            val scanned = Entry(
                hash,
                fingerprint.size,
                if (unchanged) previous!!.modifiedMs else maxOf(document.modifiedMs, previous?.let { nextTimestamp(it.modifiedMs) } ?: 0),
                false,
                origin,
                chunkCount(fingerprint.size, CHUNK_SIZE),
                "$hash-$CHUNK_SIZE",
            )
            validateEntry(scanned)
            document.path to if (unchanged) {
                previous!!
            } else scanned
        }
        val report = SyncReport()
        val merged = linkedMapOf<String, Entry>()
        val paths = (base.keys + local.keys + remote.keys).toSortedSet()
        val now = System.currentTimeMillis()
        val localCandidates = paths.associateWith { path ->
            local[path] ?: base[path]?.let {
                if (it.deleted) it else Entry("", 0, maxOf(now, nextTimestamp(it.modifiedMs)), true, origin, 0)
            }
        }
        for (path in paths) {
            currentCoroutineContext().ensureActive()
            val baseline = base[path]
            val localEntry = localCandidates[path]
            val remoteEntry = remote[path]
            val localChanged = localEntry != baseline
            val remoteChanged = remoteEntry != null && remoteEntry != baseline
            var winner = when {
                localChanged && remoteChanged -> {
                    if (localEntry != remoteEntry) report.conflicts++
                    newest(localEntry, remoteEntry)
                }
                localChanged -> localEntry
                remoteChanged -> remoteEntry
                else -> localEntry ?: remoteEntry
            } ?: continue
            if (!winner.deleted && winner != remoteEntry && objectChunkSize(winner.objectKey) != CHUNK_SIZE) {
                winner = winner.copy(chunks = chunkCount(winner.size, CHUNK_SIZE), objectKey = "${winner.hash}-$CHUNK_SIZE")
            }
            validateEntry(winner)
            merged[path] = winner
        }
        val outgoingRecords = merged.filter { (path, entry) -> entry != remote[path] }
            .map { (path, entry) -> logRecord(path, entry) }
        val manifestJson = manifestJson(merged).toString()
        reconcileGroups(set, listOf(filesId, manifestId, entriesId))
        for ((path, winner) in merged.entries.sortedBy { !it.value.deleted }) {
            currentCoroutineContext().ensureActive()
            val remoteEntry = remote[path]
            val localEntry = localCandidates[path]
            if (winner != remoteEntry) {
                // Published manifests can still reference older objects; retain their bytes.
                if (!winner.deleted) uploadFile(filesId, path, documents, winner)
                report.uploaded++
            }
            if (!sameContent(winner, localEntry)) {
                if (winner.deleted) {
                    deleteDocument(Uri.parse(set.treeUri), path, localEntry)
                }
                else {
                    val snapshot = downloadFile(filesId, path, winner)
                    try {
                        writeDocument(Uri.parse(set.treeUri), path, snapshot, winner, localEntry)
                    } finally {
                        snapshot.delete()
                    }
                }
                report.downloaded++
            }
        }
        // Publish one immutable operation per path; a stale peer cannot replace
        // unrelated updates by writing its whole snapshot over another peer's.
        for (record in outgoingRecords) {
            currentCoroutineContext().ensureActive()
            client.logAppend(entriesId, record)
        }
        // Network publication can outlast a local edit. Recheck the exact bytes
        // before recording their winning metadata as the next reconciliation base.
        for ((path, entry) in merged) {
            currentCoroutineContext().ensureActive()
            ensureLocalUnchanged(Uri.parse(set.treeUri), path, entry)
        }
        commitChecked(prefs.edit().putString("manifest.${set.id}", manifestJson),
            listOf("manifest.${set.id}"), "Cannot save manifest")
        val updated = sets().map {
            if (it.id == set.id) it.copy(lastSyncMs = System.currentTimeMillis()) else it
        }
        saveSets(updated)
        commitChecked(prefs.edit().remove("last_error"), listOf("last_error"), "Cannot save sync result")
        return report
    }

    private suspend fun readRemoteEntries(manifestId: String, entriesId: String): Map<String, Entry> {
        val remote = readLegacyManifest(manifestId).toMutableMap()
        var offset = 0L
        while (true) {
            currentCoroutineContext().ensureActive()
            val records = client.logRead(entriesId, offset)
            if (records.isEmpty()) break
            for (record in records) {
                val (path, entry) = parseLogRecord(record)
                remote[path] = newest(entry, remote[path])!!
            }
            check(offset < Long.MAX_VALUE) { "Sync log is too large" }
            offset += records.size
        }
        validateManifest(remote)
        return remote
    }

    internal suspend fun readLegacyManifest(manifestId: String): Map<String, Entry> {
        val snapshot = File.createTempFile("sync-manifest-", ".snapshot", context.cacheDir)
        try {
            var expectedHash: String? = null
            var totalSize: Long? = null
            snapshot.outputStream().use { output ->
                var offset = 0L
                while (true) {
                    currentCoroutineContext().ensureActive()
                    val range = client.kvGetSnapshotRange(manifestId, "manifest", offset, expectedHash)
                    val bytes = range.bytes
                    if (bytes == null) {
                        check(expectedHash == null && offset == 0L) { "Legacy manifest disappeared during reading" }
                        return emptyMap()
                    }
                    if (expectedHash == null) { expectedHash = range.contentHash; totalSize = range.totalSize }
                    check(range.contentHash == expectedHash && range.totalSize == totalSize && offset <= range.totalSize) {
                        "Legacy manifest snapshot changed during reading"
                    }
                    val expectedLength = minOf(CHUNK_SIZE.toLong(), range.totalSize - offset).toInt()
                    check(bytes.size == expectedLength) { "Manifest range does not match snapshot size" }
                    output.write(bytes)
                    check(offset <= Long.MAX_VALUE - bytes.size) { "Legacy manifest is too large" }
                    offset += bytes.size
                    if (offset == totalSize) break
                }
            }
            check(snapshot.inputStream().use { fingerprint(it) } == Fingerprint(expectedHash!!, totalSize!!)) {
                "Legacy manifest snapshot verification failed"
            }
            val decoder = Charsets.UTF_8.newDecoder().onMalformedInput(CodingErrorAction.REPORT)
                .onUnmappableCharacter(CodingErrorAction.REPORT)
            val text = InputStreamReader(snapshot.inputStream(), decoder).use { it.readText() }
            return parseManifest(text)
        } finally {
            snapshot.delete()
        }
    }

    private fun reconcileGroups(set: SyncSet, resourceIds: List<String>) {
        for (group in client.groups().objects()) {
            val id = group.getString("id")
            val selected = id in set.groupIds
            val resources = group.optJSONArray("resources")?.objects().orEmpty()
            for (resourceId in resourceIds) {
                val shared = resources.any {
                    val key = it.optJSONObject("key") ?: it
                    key.optString("app_id") == CenteralClient.APP_ID &&
                        key.optString("resource_id") == resourceId
                }
                if (selected && !shared) client.share(id, resourceId, true)
            }
        }
    }

    internal suspend fun scanTree(tree: Uri): List<Document> {
        val rootId = DocumentsContract.getTreeDocumentId(tree)
        return scanChildren(tree, rootId, "", emptySet())
    }

    private suspend fun scanChildren(tree: Uri, parentId: String, prefix: String, ancestors: Set<String>): List<Document> {
        check(parentId !in ancestors && ancestors.size < 256) { "Provider returned a cyclic or excessively deep folder" }
        val children = DocumentsContract.buildChildDocumentsUriUsingTree(tree, parentId)
        val output = mutableListOf<Document>()
        context.contentResolver.query(
            children,
            arrayOf(
                DocumentsContract.Document.COLUMN_DOCUMENT_ID,
                DocumentsContract.Document.COLUMN_DISPLAY_NAME,
                DocumentsContract.Document.COLUMN_MIME_TYPE,
                DocumentsContract.Document.COLUMN_LAST_MODIFIED,
            ),
            null,
            null,
            null,
        ).let { it ?: error("Cannot enumerate folder: $prefix") }.use { cursor ->
            while (cursor.moveToNext()) {
                currentCoroutineContext().ensureActive()
                val id = cursor.getString(0)
                val name = cursor.getString(1) ?: error("Provider returned an unnamed document")
                if (reservedSegment(name)) continue
                val mime = cursor.getString(2)
                val modified = cursor.getLong(3)
                val path = if (prefix.isEmpty()) name else "$prefix/$name"
                validatePath(path)
                if (mime == DocumentsContract.Document.MIME_TYPE_DIR) {
                    output += scanChildren(tree, id, path, ancestors + parentId)
                } else {
                    output += Document(
                        DocumentsContract.buildDocumentUriUsingTree(tree, id),
                        path,
                        modified,
                    )
                }
            }
        }
        check(output.map { it.path }.toSet().size == output.size) { "Folder contains duplicate document names" }
        return output
    }

    private fun fingerprintDocument(uri: Uri): Fingerprint {
        return context.contentResolver.openInputStream(uri)?.use { fingerprint(it) }
            ?: error("Cannot read document: $uri")
    }

    private suspend fun uploadFile(resourceId: String, path: String, documents: List<Document>, entry: Entry) {
        val uri = documents.firstOrNull { it.path == path }?.uri ?: error("Local file disappeared: $path")
        val chunkSize = objectChunkSize(entry.objectKey) ?: error("Missing immutable object identity")
        check(chunkSize == CHUNK_SIZE) { "Cannot upload another device's chunk layout" }
        val snapshot = File.createTempFile("sync-upload-", ".snapshot", context.cacheDir)
        try {
            context.contentResolver.openInputStream(uri)?.use { input ->
                snapshot.outputStream().use { input.copyTo(it, CHUNK_SIZE) }
            } ?: error("Cannot read local file: $path")
            check(snapshot.inputStream().use { fingerprint(it) } == Fingerprint(entry.hash, entry.size)) {
                "Local file changed during sync: $path"
            }
            DataInputStream(snapshot.inputStream().buffered(CHUNK_SIZE)).use { input ->
                for (index in 0 until entry.chunks) {
                    currentCoroutineContext().ensureActive()
                    val length = minOf(CHUNK_SIZE.toLong(), entry.size - index.toLong() * CHUNK_SIZE).toInt()
                    val bytes = ByteArray(length)
                    input.readFully(bytes)
                    client.filePut(resourceId, chunkPath(path, entry, index), bytes)
                }
                check(input.read() == -1) { "Upload snapshot changed: $path" }
            }
        } finally {
            snapshot.delete()
        }
    }

    private suspend fun downloadFile(resourceId: String, path: String, entry: Entry): File {
        val snapshot = File.createTempFile("sync-download-", ".snapshot", context.cacheDir)
        val chunkSize = objectChunkSize(entry.objectKey) ?: 512 * 1024
        try {
            snapshot.outputStream().use { output ->
                for (index in 0 until entry.chunks) {
                    val expected = minOf(chunkSize.toLong(), entry.size - index.toLong() * chunkSize).toInt()
                    var offset = 0
                    do {
                        currentCoroutineContext().ensureActive()
                        val length = minOf(CHUNK_SIZE, expected - offset)
                        val bytes = client.fileGetRange(resourceId, chunkPath(path, entry, index), offset, maxOf(1, length))
                            ?: error("Remote file chunk disappeared: $path")
                        check(bytes.size == length) { "Remote file chunk size does not match manifest: $path" }
                        output.write(bytes)
                        offset += length
                    } while (offset < expected)
                }
            }
            check(snapshot.inputStream().use { fingerprint(it) } == Fingerprint(entry.hash, entry.size)) {
                "Download verification failed: $path"
            }
            return snapshot
        } catch (failure: Exception) {
            snapshot.delete()
            throw failure
        }
    }

    private fun ensureLocalUnchanged(tree: Uri, path: String, expected: Entry?) {
        val current = findDocument(tree, path)
        if (expected == null || expected.deleted) {
            check(current == null) { "Local file appeared during sync: $path" }
        } else {
            val fingerprint = current?.let { fingerprintDocument(it) }
                ?: error("Local file disappeared during sync: $path")
            check(fingerprint == Fingerprint(expected.hash, expected.size)) {
                "Local file changed during sync: $path"
            }
        }
    }

    internal fun writeDocument(tree: Uri, path: String, snapshot: File, incoming: Entry, expected: Entry?) {
        validatePath(path)
        val parts = path.split('/')
        var parent = DocumentsContract.getTreeDocumentId(tree)
        for (part in parts.dropLast(1)) {
            val existing = findChild(tree, parent, part)
            if (existing != null) {
                check(existing.directory) { "A file blocks the folder: $part" }
                parent = existing.id
            } else {
                parent = DocumentsContract.createDocument(
                    context.contentResolver,
                    DocumentsContract.buildDocumentUriUsingTree(tree, parent),
                    DocumentsContract.Document.MIME_TYPE_DIR,
                    part,
                )?.let(DocumentsContract::getDocumentId)
                ?: error("Cannot create folder: $part")
            }
        }
        val name = parts.last()
        val existing = findChild(tree, parent, name)
        existing?.takeIf { it.directory }?.let { ensureLogicallyEmpty(tree, it.id, emptySet()) }
        val previousIds = childIds(tree, parent)
        val transaction = UUID.randomUUID().toString()
        val stageName = ".centeralsync-stage-$transaction"
        val backupName = ".centeralsync-backup-$transaction"
        val journal = JSONObject().apply {
            put("tree", tree.toString())
            put("operation", "replace")
            put("parent", parent)
            put("name", name)
            put("stage", stageName)
            put("backup", backupName)
            put("had_original", existing != null)
            put("original_directory", existing?.directory == true)
            put("path", path)
            put("committed", false)
            put("hash", incoming.hash)
            put("size", incoming.size)
            existing?.let { put("original_id", it.id) }
            expected?.takeIf { !it.deleted }?.let {
                put("original_hash", it.hash)
                put("original_size", it.size)
            }
        }
        saveReplacement(journal)
        var publishedCommitted = false
        try {
            val createdStage = DocumentsContract.createDocument(
                context.contentResolver,
                DocumentsContract.buildDocumentUriUsingTree(tree, parent),
                "application/octet-stream",
                stageName,
            ) ?: error("Cannot stage file: $path")
            check(createdStage.authority == tree.authority) { "Provider returned a staging document outside the selected provider" }
            val stageId = DocumentsContract.getDocumentId(createdStage)
            val stage = DocumentsContract.buildDocumentUriUsingTree(tree, stageId)
            check(stageId !in previousIds && findChild(tree, parent, stageName)?.id == stageId) {
                "Provider changed the staging name: $path"
            }
            check(fingerprintDocument(stage) == Fingerprint(sha256(ByteArray(0)), 0)) {
                "Provider did not create a new empty staging document: $path"
            }
            journal.put("stage_id", stageId).put("destination_id", stageId)
            saveReplacement(journal)
            context.contentResolver.openOutputStream(stage, "wt")?.use { output ->
                snapshot.inputStream().use { it.copyTo(output, CHUNK_SIZE) }
            }
                ?: error("Cannot write staged file: $path")
            check(fingerprintDocument(stage) == Fingerprint(incoming.hash, incoming.size)) {
                "Staged file verification failed: $path"
            }
            ensureLocalUnchanged(tree, path, expected)
            existing?.let {
                val backup = DocumentsContract.renameDocument(context.contentResolver, it.uri, backupName)
                    ?: error("Provider cannot preserve original file: $path")
                check(backup.authority == tree.authority) { "Provider changed the backup authority" }
                val backupId = DocumentsContract.getDocumentId(backup)
                val savedBackup = findChild(tree, parent, backupName)
                check(savedBackup != null && savedBackup.id == backupId && savedBackup.directory == it.directory) {
                    "Provider changed the original backup identity: $path"
                }
                journal.put("backup_id", backupId)
                saveReplacement(journal)
                check(it.directory || fingerprintDocument(savedBackup.uri) ==
                    Fingerprint(journal.getString("original_hash"), journal.getLong("original_size"))) {
                    "Original changed while it was claimed; publication stopped"
                }
                retainBackup(journal, savedBackup)
            }
            val destination = DocumentsContract.renameDocument(context.contentResolver, stage, name)
                ?: error("Provider cannot publish staged file: $path")
            check(destination.authority == tree.authority) { "Provider changed the published document authority" }
            val published = findChild(tree, parent, name) ?: error("Published file disappeared: $path")
            check(published.id == DocumentsContract.getDocumentId(destination)) { "Provider changed the published document identity: $path" }
            check(fingerprintDocument(published.uri) == Fingerprint(incoming.hash, incoming.size)) {
                "Published file verification failed: $path"
            }
            journal.put("destination_id", published.id).put("committed", true)
            saveReplacement(journal)
            publishedCommitted = true
            recoverReplacement()
        } catch (failure: Exception) {
            try {
                recoverReplacement(forceRollback = !publishedCommitted, journalOverride = journal)
            } catch (recoveryFailure: Exception) {
                failure.addSuppressed(recoveryFailure)
                throw IllegalStateException("${failure.message}; ${recoveryFailure.message}", failure)
            }
            if (!publishedCommitted && journal.getBoolean("had_original")) {
                throw IllegalStateException("${failure.message}; original preserved at $path", failure)
            }
            throw failure
        }
    }

    // A provider may not offer atomic replacement. Keep the old document and a
    // durable journal until the staged document has been published and verified.
    internal fun recoverReplacement(forceRollback: Boolean = false, journalOverride: JSONObject? = null) {
        val journal = journalOverride ?: prefs.getString("replacement", null)?.let(::JSONObject) ?: return
        if (forceRollback && journal.getBoolean("committed")) {
            journal.put("committed", false)
            saveReplacement(journal)
        }
        val tree = Uri.parse(journal.getString("tree"))
        val parent = journal.getString("parent")
        val name = journal.getString("name")
        val backup = findChild(tree, parent, journal.getString("backup"))
        val stage = findChild(tree, parent, journal.getString("stage"))
        val destination = findChild(tree, parent, name)
        val rollback = journal.optString("rollback_name").takeIf { it.isNotEmpty() }?.let { findChild(tree, parent, it) }
        val identities = listOfNotNull(backup, stage, destination, rollback).map { it.id }
        check(identities.toSet().size == identities.size) { "Provider reused document identities; recovery documents are retained" }
        val incoming = Fingerprint(journal.getString("hash"), journal.getLong("size"))
        val originalDirectory = journal.getBoolean("original_directory")
        val deleting = journal.optString("operation", "replace") == "delete"
        backup?.let {
            val expectedId = journal.optString("backup_id", journal.optString("original_id"))
            check(it.id == expectedId && it.directory == originalDirectory) {
                "Original backup identity changed; preserved as ${journal.getString("backup")}"
            }
        }
        stage?.let {
            check(it.id == journal.optString("stage_id") && !it.directory) {
                "Staging identity changed; document is retained for recovery"
            }
            val staged = fingerprintDocument(it.uri)
            check(staged == incoming || staged == Fingerprint(sha256(ByteArray(0)), 0)) {
                "Staged bytes changed; document is retained for recovery"
            }
        }
        rollback?.let {
            check(!it.directory && it.id == journal.optString("rollback_id", journal.optString("destination_id"))) {
                "Interrupted replacement identity changed; retained as ${journal.getString("rollback_name")}"
            }
            retainBackup(JSONObject(journal.toString()).put("backup", journal.getString("rollback_name"))
                .put("operation", "interrupted replacement"), it)
        }
        if (journal.getBoolean("committed") && !forceRollback) {
            check(!journal.getBoolean("had_original") || backup != null) {
                "Claimed original is missing; recovery record for ${journal.getString("backup")} is retained"
            }
            check(deleting || (destination != null && destination.id == journal.getString("destination_id") && !destination.directory &&
                fingerprintDocument(destination.uri) == incoming)) {
                "Committed replacement changed or disappeared; original is retained"
            }
            backup?.let { retainBackup(journal, it) }
        } else if (backup != null) {
            destination?.let {
                check(!deleting && it.id == journal.getString("destination_id") && !it.directory) {
                    "Destination changed during recovery; original is retained as ${journal.getString("backup")}" }
                retainRollbackDestination(tree, parent, journal, it)
            }
            val restored = DocumentsContract.renameDocument(context.contentResolver, backup.uri, name)
                ?: error("Cannot restore original $name; preserved as ${journal.getString("backup")}")
            check(restored.authority == tree.authority) { "Provider changed the restored document authority" }
            val restoredDocument = findChild(tree, parent, name)
            check(restoredDocument != null && restoredDocument.id == DocumentsContract.getDocumentId(restored) &&
                restoredDocument.directory == originalDirectory) {
                "Provider changed the restored file identity: $name"
            }
            journal.put("original_id", restoredDocument.id)
            saveReplacement(journal)
            forgetRestoredBackup(journal, backup.id)
        } else if (journal.getBoolean("had_original")) {
            check(destination != null && destination.id == journal.getString("original_id") && destination.directory == originalDirectory) {
                "Original file disappeared or changed identity during replacement: $name"
            }
        }
        stage?.let { deleteChecked(it.uri) }
        commitChecked(prefs.edit().remove("replacement"), listOf("replacement"), "Cannot clear replacement recovery state")
    }

    private fun saveReplacement(journal: JSONObject) {
        commitChecked(prefs.edit().putString("replacement", journal.toString()), listOf("replacement"),
            "Cannot save replacement recovery state")
    }

    private fun retainBackup(journal: JSONObject, backup: Child) {
        val backups = JSONArray(prefs.getString("retained_backups", prefs.getString("directory_backups", "[]")) ?: "[]")
        if (backups.objects().none { it.getString("tree") == journal.getString("tree") && it.getString("id") == backup.id }) {
            backups.put(JSONObject().put("tree", journal.getString("tree")).put("id", backup.id)
                .put("name", journal.getString("backup")).put("path", journal.getString("path"))
                .put("directory", backup.directory).put("reason", journal.optString("operation", "replace")))
        }
        val info = retainedInfo(backups)
        commitChecked(prefs.edit().putString("retained_backups", backups.toString()).putString("last_info", info),
            listOf("retained_backups", "last_info"), "Cannot save original backup record; preserved as ${journal.getString("backup")}")
    }

    private fun forgetRestoredBackup(journal: JSONObject, backupId: String) {
        val records = JSONArray(prefs.getString("retained_backups", "[]") ?: "[]").objects()
        val retained = records.filterNot { it.getString("tree") == journal.getString("tree") && it.getString("id") == backupId }
        if (records.size == retained.size) return
        val info = "Original restored at ${journal.getString("path")}.\n${retainedInfo(JSONArray(retained))}"
        commitChecked(prefs.edit().putString("retained_backups", JSONArray(retained).toString()).putString("last_info", info),
            listOf("retained_backups", "last_info"), "Cannot update restored original record")
    }

    private fun retainedInfo(backups: JSONArray): String = "${backups.length()} sync backup(s) retained.\n" +
        backups.objects().joinToString("\n") { "${it.getString("path")} -> ${it.getString("name")}" }

    private fun retainRollbackDestination(tree: Uri, parent: String, journal: JSONObject, destination: Child) {
        val name = journal.optString("rollback_name").ifEmpty { ".centeralsync-recovery-${UUID.randomUUID()}" }
        journal.put("rollback_name", name)
        saveReplacement(journal)
        val renamed = DocumentsContract.renameDocument(context.contentResolver, destination.uri, name)
            ?: error("Cannot preserve interrupted replacement; original remains in its backup")
        check(renamed.authority == tree.authority) { "Provider changed recovery authority" }
        val claimed = findChild(tree, parent, name)
        check(claimed != null && claimed.id == DocumentsContract.getDocumentId(renamed) && !claimed.directory) {
            "Provider changed the interrupted replacement identity"
        }
        journal.put("rollback_id", claimed.id)
        saveReplacement(journal)
        retainBackup(JSONObject(journal.toString()).put("backup", name).put("operation", "interrupted replacement"), claimed)
    }

    private fun ensureLogicallyEmpty(tree: Uri, id: String, ancestors: Set<String>) {
        check(id !in ancestors && ancestors.size < 256) { "Provider returned a cyclic folder" }
        val uri = DocumentsContract.buildChildDocumentsUriUsingTree(tree, id)
        context.contentResolver.query(uri, arrayOf(DocumentsContract.Document.COLUMN_DOCUMENT_ID,
            DocumentsContract.Document.COLUMN_MIME_TYPE), null, null, null)
            .let { it ?: error("Cannot verify the folder is empty") }.use { cursor ->
                while (cursor.moveToNext()) {
                    check(cursor.getString(1) == DocumentsContract.Document.MIME_TYPE_DIR) {
                        "Folder still contains a file; replacement is stopped"
                    }
                    ensureLogicallyEmpty(tree, cursor.getString(0), ancestors + id)
                }
            }
    }

    internal fun commitChecked(editor: android.content.SharedPreferences.Editor, keys: List<String>, message: String) {
        val previous = prefs.all.filterKeys { it in keys }
        if (editor.commit()) return
        // Android updates its in-memory map even when disk persistence fails.
        // Restore both values and their types before throwing or recovering.
        val restore = prefs.edit()
        for (key in keys) {
            when (val value = previous[key]) {
                null -> restore.remove(key)
                is String -> restore.putString(key, value)
                is Boolean -> restore.putBoolean(key, value)
                is Int -> restore.putInt(key, value)
                is Long -> restore.putLong(key, value)
                is Float -> restore.putFloat(key, value)
                is Set<*> -> restore.putStringSet(key, value.map { it as String }.toSet())
                else -> error("Cannot restore preference type: $key")
            }
        }
        restore.commit()
        error(message)
    }

    private fun deleteChecked(uri: Uri) {
        check(DocumentsContract.deleteDocument(context.contentResolver, uri)) { "Provider rejected document deletion" }
    }

    internal fun deleteDocument(tree: Uri, path: String, expected: Entry?) {
        ensureLocalUnchanged(tree, path, expected)
        val original = findDocument(tree, path) ?: return
        val scanned = expected?.takeIf { !it.deleted } ?: error("Deletion has no scanned original")
        val parts = path.split('/')
        var parent = DocumentsContract.getTreeDocumentId(tree)
        for (part in parts.dropLast(1)) {
            val child = findChild(tree, parent, part) ?: error("Deletion parent disappeared: $path")
            check(child.directory) { "Deletion parent changed type: $path" }
            parent = child.id
        }
        val name = parts.last()
        val child = findChild(tree, parent, name) ?: error("Deletion target disappeared: $path")
        check(!child.directory && child.id == DocumentsContract.getDocumentId(original)) {
            "Deletion target changed identity: $path"
        }
        val transaction = UUID.randomUUID().toString()
        val backupName = ".centeralsync-backup-$transaction"
        check(findChild(tree, parent, backupName) == null) { "Deletion backup already exists" }
        val journal = JSONObject().apply {
            put("operation", "delete")
            put("tree", tree.toString())
            put("parent", parent)
            put("name", name)
            put("stage", ".centeralsync-stage-$transaction")
            put("backup", backupName)
            put("path", path)
            put("had_original", true)
            put("original_directory", false)
            put("original_id", child.id)
            put("original_hash", scanned.hash)
            put("original_size", scanned.size)
            put("hash", "")
            put("size", 0)
            put("committed", false)
        }
        saveReplacement(journal)
        var committed = false
        try {
            val claimed = DocumentsContract.renameDocument(context.contentResolver, child.uri, backupName)
                ?: error("Provider cannot preserve deletion target: $path")
            check(claimed.authority == tree.authority) { "Provider changed deletion backup authority" }
            val backup = findChild(tree, parent, backupName)
            check(backup != null && !backup.directory && backup.id == DocumentsContract.getDocumentId(claimed)) {
                "Provider changed deletion backup identity: $path"
            }
            journal.put("backup_id", backup.id)
            saveReplacement(journal)
            check(fingerprintDocument(backup.uri) == Fingerprint(scanned.hash, scanned.size)) {
                "Original changed while deletion was claimed; deletion stopped"
            }
            retainBackup(journal, backup)
            check(findChild(tree, parent, name) == null) { "Local file appeared during deletion: $path" }
            journal.put("committed", true)
            saveReplacement(journal)
            committed = true
            recoverReplacement()
        } catch (failure: Exception) {
            try {
                recoverReplacement(forceRollback = !committed, journalOverride = journal)
            } catch (recoveryFailure: Exception) {
                failure.addSuppressed(recoveryFailure)
                throw IllegalStateException("${failure.message}; ${recoveryFailure.message}", failure)
            }
            if (!committed) throw IllegalStateException("${failure.message}; original preserved at $path", failure)
            throw failure
        }
    }

    private fun findDocument(tree: Uri, path: String): Uri? {
        validatePath(path)
        var parent = DocumentsContract.getTreeDocumentId(tree)
        var uri: Uri? = null
        val parts = path.split('/')
        for ((index, part) in parts.withIndex()) {
            val child = findChild(tree, parent, part) ?: return null
            if (child.directory != (index < parts.lastIndex)) return null
            parent = child.id
            uri = child.uri
        }
        return uri
    }

    private data class Child(val id: String, val uri: Uri, val directory: Boolean)

    private fun childIds(tree: Uri, parentId: String): Set<String> {
        val uri = DocumentsContract.buildChildDocumentsUriUsingTree(tree, parentId)
        return context.contentResolver.query(uri, arrayOf(DocumentsContract.Document.COLUMN_DOCUMENT_ID), null, null, null)
            .let { it ?: error("Cannot enumerate document identities") }.use { cursor ->
                val ids = mutableSetOf<String>()
                while (cursor.moveToNext()) check(ids.add(cursor.getString(0))) { "Provider returned duplicate document identities" }
                ids
            }
    }

    private fun findChild(tree: Uri, parentId: String, name: String): Child? {
        val children = DocumentsContract.buildChildDocumentsUriUsingTree(tree, parentId)
        context.contentResolver.query(
            children,
            arrayOf(
                DocumentsContract.Document.COLUMN_DOCUMENT_ID,
                DocumentsContract.Document.COLUMN_DISPLAY_NAME,
                DocumentsContract.Document.COLUMN_MIME_TYPE,
            ),
            null,
            null,
            null,
        ).let { it ?: error("Cannot enumerate document children") }.use { cursor ->
            var found: Child? = null
            while (cursor.moveToNext()) if (cursor.getString(1) == name) {
                check(found == null) { "Provider returned duplicate document names: $name" }
                val id = cursor.getString(0)
                found = Child(id, DocumentsContract.buildDocumentUriUsingTree(tree, id),
                    cursor.getString(2) == DocumentsContract.Document.MIME_TYPE_DIR)
            }
            return found
        }
    }

    private fun saveSets(sets: List<SyncSet>) {
        val array = JSONArray()
        sets.forEach { set ->
            array.put(JSONObject().apply {
                put("id", set.id)
                put("name", set.name)
                put("tree_uri", set.treeUri)
                put("group_ids", JSONArray(set.groupIds.toList()))
                put("last_sync_ms", set.lastSyncMs)
            })
        }
        commitChecked(prefs.edit().putString("sets", array.toString()), listOf("sets"), "Cannot save sync folders")
    }

    private fun parseSets(json: String) = JSONArray(json).objects().map { item ->
        require(validSetId(item.getString("id"))) { "Invalid saved sync folder identity" }
        SyncSet(
            item.getString("id"),
            item.getString("name"),
            item.getString("tree_uri"),
            item.optJSONArray("group_ids")?.strings()?.toSet().orEmpty(),
            item.optLong("last_sync_ms"),
        )
    }
}

internal fun parseManifest(json: String): Map<String, Entry> {
    val document = JSONObject(json)
    require(document.has("entries") || document.length() == 0) { "Manifest entries are missing" }
    val root = if (document.has("entries")) document.getJSONObject("entries") else JSONObject()
    return root.keys().asSequence().associateWith { path ->
        validatePath(path)
        val entry = root.getJSONObject(path)
        val parsed = Entry(
            strictString(entry, "content_hash"),
            strictLong(entry, "size"),
            strictLong(entry, "modified_ms"),
            entry.get("deleted").let { require(it is Boolean) { "Invalid manifest deleted flag" }; it },
            strictString(entry, "origin"),
            (if (entry.has("chunks")) strictLong(entry, "chunks") else 1L).let {
                require(it in 0..Int.MAX_VALUE.toLong()) { "Invalid manifest chunk count" }; it.toInt()
            },
            if (entry.has("object_key") && !entry.isNull("object_key")) strictString(entry, "object_key") else null,
        )
        validateEntry(parsed)
        parsed
    }.also { validateManifest(it) }
}

internal fun manifestJson(entries: Map<String, Entry>) = JSONObject().apply {
    validateManifest(entries)
    put("entries", JSONObject().apply {
        entries.forEach { (path, entry) ->
            validatePath(path)
            validateEntry(entry)
            put(path, JSONObject().apply {
                put("content_hash", entry.hash)
                put("size", entry.size)
                put("modified_ms", entry.modifiedMs)
                put("deleted", entry.deleted)
                put("origin", entry.origin)
                put("chunks", entry.chunks)
                entry.objectKey?.let { put("object_key", it) }
            })
        }
    })
}

internal fun newest(left: Entry?, right: Entry?): Entry? = when {
    left == null -> right
    right == null -> left
    compareValuesBy(left, right, Entry::modifiedMs, Entry::origin, Entry::hash,
        Entry::deleted, Entry::size, Entry::chunks, Entry::objectKey) >= 0 -> left
    else -> right
}

internal fun sameContent(left: Entry, right: Entry?): Boolean = right != null &&
    left.deleted == right.deleted && (left.deleted || (left.hash == right.hash && left.size == right.size))

internal fun sha256(bytes: ByteArray): String = MessageDigest.getInstance("SHA-256")
    .digest(bytes)
    .joinToString("") { "%02x".format(it) }

internal fun fingerprint(input: InputStream): Fingerprint {
    val digest = MessageDigest.getInstance("SHA-256")
    val buffer = ByteArray(CHUNK_SIZE)
    var size = 0L
    while (true) {
        val count = input.read(buffer)
        if (count < 0) break
        if (count == 0) {
            val byte = input.read()
            if (byte < 0) break
            digest.update(byte.toByte())
            size++
        } else {
            digest.update(buffer, 0, count)
            size += count
        }
    }
    return Fingerprint(digest.digest().joinToString("") { "%02x".format(it) }, size)
}

internal fun validateManifest(entries: Map<String, Entry>) {
    fun canonical(path: String) = Normalizer.normalize(path, Normalizer.Form.NFC).lowercase(Locale.ROOT)
    val folded = entries.keys.map { canonical(it) }
    require(folded.toSet().size == entries.size) { "Manifest contains paths that alias on another platform" }
    val live = entries.filterValues { !it.deleted }.keys.map { canonical(it) }.toSet()
    for (path in live) {
        val parts = path.split('/')
        for (length in 1 until parts.size) {
            require(parts.take(length).joinToString("/") !in live) { "Manifest contains a file and its descendant: $path" }
        }
    }
}

internal fun chunkPath(path: String, entry: Entry, index: Int): String {
    validatePath(path)
    validateEntry(entry)
    require(index >= 0 && index < entry.chunks) { "Invalid chunk index" }
    return ".centeralsync/objects/${entry.objectKey ?: sha256(path.toByteArray(Charsets.UTF_8))}/${index.toString().padStart(8, '0')}"
}

internal fun validSetId(id: String) = Regex("[0-9a-f]{32}").matches(id)

internal fun reservedSegment(segment: String) =
    segment.lowercase().let { it == ".centeralsync" || it.startsWith(".centeralsync-") }

internal fun validatePath(path: String) {
    require(path.isNotEmpty() && path.toByteArray(Charsets.UTF_8).size <= 4096 &&
        path.none { it in "\\:<>\"|?*" } && '\u0000' !in path &&
        path.withIndex().all { (index, char) ->
            when {
                char.isHighSurrogate() -> index + 1 < path.length && path[index + 1].isLowSurrogate()
                char.isLowSurrogate() -> index > 0 && path[index - 1].isHighSurrogate()
                else -> true
            }
        } &&
        path.none { Character.isISOControl(it) } && path.split('/').all { segment ->
            segment.isNotEmpty() && segment != "." && segment != ".." && !reservedSegment(segment) &&
                !segment.endsWith('.') && !segment.endsWith(' ') &&
                !Regex("(?i)(CON|PRN|AUX|NUL|COM[1-9]|LPT[1-9])").matches(segment.substringBefore('.'))
        }) {
        "Unsafe sync path: $path"
    }
}

internal fun objectChunkSize(key: String?): Int? = key?.substringAfterLast('-')?.toIntOrNull()

internal fun chunkCount(size: Long, chunkSize: Int): Int {
    require(size >= 0 && chunkSize > 0) { "Invalid file size" }
    val count = if (size == 0L) 1 else (size - 1) / chunkSize + 1
    require(count <= Int.MAX_VALUE) { "File requires too many chunks" }
    return count.toInt()
}

internal fun validateEntry(entry: Entry) {
    require(entry.size >= 0 && entry.modifiedMs >= 0) { "Invalid manifest entry size or timestamp" }
    require(Regex("[0-9a-fA-F-]{1,128}").matches(entry.origin)) { "Invalid manifest origin" }
    if (entry.deleted) {
        require(entry.hash.isEmpty() && entry.size == 0L && entry.chunks == 0 && entry.objectKey == null) {
            "Invalid deleted manifest entry"
        }
    } else {
        require(Regex("[0-9a-f]{64}").matches(entry.hash)) { "Invalid manifest content hash" }
        val size = if (entry.objectKey == null) 512 * 1024 else {
            require(entry.objectKey == "${entry.hash}-32768" || entry.objectKey == "${entry.hash}-524288") {
                "Invalid immutable object identity"
            }
            objectChunkSize(entry.objectKey)!!
        }
        require(entry.chunks == chunkCount(entry.size, size)) { "Manifest chunk count does not match size" }
    }
}

private fun strictString(json: JSONObject, name: String): String = json.get(name).let {
    require(it is String) { "Invalid manifest string: $name" }
    it
}

private fun strictLong(json: JSONObject, name: String): Long = json.get(name).let {
    require(it is Long || it is Int) { "Invalid manifest integer: $name" }
    (it as Number).toLong()
}

internal fun nextTimestamp(previous: Long): Long {
    require(previous < Long.MAX_VALUE) { "Manifest timestamp cannot be advanced" }
    return previous + 1
}

internal fun logRecord(path: String, entry: Entry): ByteArray {
    val encoded = JSONObject().put("path", path)
        .put("entry", manifestJson(mapOf(path to entry)).getJSONObject("entries").getJSONObject(path))
        .toString().toByteArray(Charsets.UTF_8)
    require(encoded.size <= 16 * 1024) { "Sync entry exceeds the log record limit" }
    return encoded
}

internal fun parseLogRecord(record: ByteArray): Pair<String, Entry> {
    require(record.size <= 16 * 1024) { "Sync log record exceeds the transfer limit" }
    val json = JSONObject(decodeUtf8(record))
    val path = strictString(json, "path")
    val entries = parseManifest(JSONObject().put("entries", JSONObject().put(path, json.getJSONObject("entry"))).toString())
    return path to entries.getValue(path)
}

private fun decodeUtf8(bytes: ByteArray): String = Charsets.UTF_8.newDecoder()
    .onMalformedInput(CodingErrorAction.REPORT).onUnmappableCharacter(CodingErrorAction.REPORT)
    .decode(ByteBuffer.wrap(bytes)).toString()

private fun JSONArray.objects() = (0 until length()).map { getJSONObject(it) }
private fun JSONArray.strings() = (0 until length()).map { getString(it) }
