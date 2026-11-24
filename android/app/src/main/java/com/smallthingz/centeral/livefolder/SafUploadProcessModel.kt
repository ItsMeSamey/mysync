package com.smallthingz.centeral.livefolder

import android.content.Intent
import org.json.JSONObject

/** Immutable authenticated pre-Open profile; capabilities may only narrow its bounds. */
internal data class SafUploadProfile(val kind: String, val maxFileBytes: Long, val maxChunkBytes: Int) {
    init {
        require(kind in setOf("legacy_v1", "stream_v2"))
        require(maxFileBytes in 1..(64L * 1024 * 1024) && maxChunkBytes in setOf(8192, 32768, 65503))
        require(kind != "legacy_v1" || maxFileBytes == 16L * 1024 * 1024 && maxChunkBytes == 8192)
    }
    fun limits() = JSONObject().put("max_file_bytes",maxFileBytes).put("max_receiving_bytes",64L*1024*1024)
        .put("max_operations",8).also { if(maxChunkBytes!=8192)it.put("max_chunk_bytes",maxChunkBytes) }
    fun json() = JSONObject().put("kind",kind).also { if(kind=="stream_v2")it.put("limits",limits()) }
    companion object {
        val Legacy = SafUploadProfile("legacy_v1",16L*1024*1024,8192)
        fun parse(j: JSONObject): SafUploadProfile {
            val kind=j.text("kind")
            if(kind=="legacy_v1") { j.exact("kind"); return Legacy }
            require(kind=="stream_v2");j.exact("kind","limits")
            val limits=j.getJSONObject("limits")
            limits.exact(*if(limits.has("max_chunk_bytes"))arrayOf("max_file_bytes","max_receiving_bytes","max_operations","max_chunk_bytes")
                else arrayOf("max_file_bytes","max_receiving_bytes","max_operations"))
            require(limits.integer("max_receiving_bytes")==64L*1024*1024 && limits.integer("max_operations")==8L)
            val chunk=if(limits.has("max_chunk_bytes"))limits.integer("max_chunk_bytes") else 8192L
            require(chunk in setOf(8192L,32768L,65503L))
            return SafUploadProfile(kind,limits.integer("max_file_bytes"),chunk.toInt())
        }
    }
}

internal fun uploadNameValid(name: String): Boolean {
    if (name.isEmpty() || name.toByteArray(Charsets.UTF_8).size > 255 || name in setOf(".", "..") ||
        name.endsWith('.') || name.endsWith(' ') || name.startsWith(".centeral-") || name.startsWith(".centeralsync-") ||
        name.any { it.isISOControl() || it in "/\\:<>\"|?*" }) return false
    val stem = name.substringBefore('.').uppercase(java.util.Locale.ROOT)
    return stem !in setOf("CON", "PRN", "AUX", "NUL") &&
        !(stem.length == 4 && (stem.startsWith("COM") || stem.startsWith("LPT")) && stem[3] in '1'..'9')
}
internal data class SafUploadIntent(val parent: String, val name: String, val size: Long, val sha256: String) {
    init { require(copyId(parent) && uploadNameValid(name) && size in 0..SAF_UPLOAD_MAX_BYTES.toLong() && copyHash(sha256)) }
    fun json() = JSONObject().put("parent", parent).put("name", name).put("size", size).put("sha256", sha256)
    companion object { fun parse(j: JSONObject): SafUploadIntent {
        j.exact("parent", "name", "size", "sha256")
        return SafUploadIntent(j.text("parent"), j.text("name"), j.integer("size"), j.text("sha256"))
    } }
}
internal enum class SafUploadRemotePhase { Receiving, Committed, Cancelled, Conflict, RecoveryRequired }
internal data class SafUploadReceipt(val operation: Long, val intent: SafUploadIntent, val bytes: Long,
    val sha256: String, val phase: SafUploadRemotePhase) {
    init { require(operation > 0 && bytes in 0..intent.size && copyHash(sha256))
        require(phase != SafUploadRemotePhase.Committed || bytes == intent.size && sha256 == intent.sha256) }
    val terminal: Boolean get() = phase in setOf(SafUploadRemotePhase.Committed, SafUploadRemotePhase.Cancelled, SafUploadRemotePhase.Conflict)
    fun json() = JSONObject().put("operation", operation).put("intent", intent.json()).put("bytes", bytes)
        .put("sha256", sha256).put("phase", when (phase) {
            SafUploadRemotePhase.Receiving -> "receiving"; SafUploadRemotePhase.Committed -> "committed"
            SafUploadRemotePhase.Cancelled -> "cancelled"; SafUploadRemotePhase.Conflict -> "conflict"
            SafUploadRemotePhase.RecoveryRequired -> "recovery_required"
        })
    companion object { fun parse(j: JSONObject): SafUploadReceipt {
        j.exact("operation", "intent", "bytes", "sha256", "phase")
        val phase = when (j.text("phase")) {
            "receiving" -> SafUploadRemotePhase.Receiving; "committed" -> SafUploadRemotePhase.Committed
            "cancelled" -> SafUploadRemotePhase.Cancelled; "conflict" -> SafUploadRemotePhase.Conflict
            "recovery_required" -> SafUploadRemotePhase.RecoveryRequired; else -> error("Unknown upload phase")
        }
        return SafUploadReceipt(j.integer("operation"), SafUploadIntent.parse(j.getJSONObject("intent")), j.integer("bytes"), j.text("sha256"), phase)
    } }
}
internal data class SafUploadCapabilities(val maxFileBytes: Long, val maxChunkBytes: Int) {
    init { require(maxFileBytes in 0..SAF_UPLOAD_MAX_BYTES.toLong() && maxChunkBytes in 1..SAF_UPLOAD_CHUNK_BYTES) }
    companion object { fun parse(j: JSONObject, profile: SafUploadProfile = SafUploadProfile.Legacy): SafUploadCapabilities {
        j.exact("kind", "max_file_bytes", "max_chunk_bytes", "new_file_only")
        require(j.text("kind") == "capabilities" && j.get("new_file_only") == true)
        val chunk = j.integer("max_chunk_bytes"); require(chunk in 1..SAF_UPLOAD_CHUNK_BYTES.toLong())
        return SafUploadCapabilities(j.integer("max_file_bytes"), chunk.toInt()).also {
            require(it.maxFileBytes<=profile.maxFileBytes && it.maxChunkBytes<=profile.maxChunkBytes)
        }
    } }
}
internal data class SafUploadDirectoryEntry(val handle: String, val name: String, val directory: Boolean, val size: Long?)
internal data class SafUploadDirectoryPage(val parent: String, val requestId: Long, val entries: List<SafUploadDirectoryEntry>, val nextCursor: String?) {
    companion object { fun parse(parent: String, requestId: Long, reply: JSONObject, previousCursor: String?): SafUploadDirectoryPage {
        reply.exact("kind", "page"); require(reply.text("kind") == "directory" && requestId > 0 && copyId(parent))
        val j = reply.getJSONObject("page"); j.exact("kind", "entries", "next_cursor"); require(j.text("kind") == "entries")
        val a = j.getJSONArray("entries"); require(a.length() <= 32)
        val entries = List(a.length()) { index ->
            val row = a.getJSONObject(index); row.exact("handle", "name", "directory", "size")
            val handle = row.text("handle"); val name = row.text("name")
            require(copyId(handle) && name.isNotEmpty() && name.toByteArray(Charsets.UTF_8).size <= 255 && name.none(Char::isISOControl))
            val directory = row.get("directory") as? Boolean ?: error("Invalid directory flag")
            val size = if (row.isNull("size")) null else row.integer("size").also { require(it >= 0) }
            SafUploadDirectoryEntry(handle, name, directory, size)
        }
        require(entries.map { it.handle }.toSet().size == entries.size)
        val cursor = if (j.isNull("next_cursor")) null else j.text("next_cursor").also { require(copyId(it) && it != previousCursor) }
        return SafUploadDirectoryPage(parent, requestId, entries, cursor)
    } }
}
internal data class SafUploadPickerRequest(val claim: SafUploadSourceClaim, val parent: String, val newName: String) {
    init { require(copyId(parent) && uploadNameValid(newName)) }
    fun intent() = Intent(Intent.ACTION_OPEN_DOCUMENT).addCategory(Intent.CATEGORY_OPENABLE)
        .setType("*/*").addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
    fun json() = JSONObject().put("owner", claim.owner.json()).put("target", claim.target.json())
        .put("session", claim.session).put("picker_id", claim.pickerId).put("parent", parent).put("name", newName)
}
internal enum class SafUploadProcessPhase {
    Opening, Browsing, AwaitingSource, Capturing, AwaitingConfirmation, Uploading, Stopping, CleanupRequired, Added, Ended,
}
internal enum class SafUploadInventoryStatus { Pending, Observed, Failed }
internal data class SafUploadColdInventory(val status: SafUploadInventoryStatus, val unresolvedOperations: List<String>, val unknownRecords: Int,
    val allocator: SafUploadAllocatorInventory = SafUploadAllocatorInventory(SafUploadInventoryStatus.Observed)) {
    val admissionBlocked: Boolean get() = status != SafUploadInventoryStatus.Observed || unresolvedOperations.isNotEmpty() || unknownRecords != 0 || allocator.admissionBlocked
}
internal data class SafUploadProcessView(
    val revision: Long, val operationId: String, val owner: SafExportOwner, val target: FolderRequesterTarget,
    val context: FolderUploadContext?, val phase: SafUploadProcessPhase, val admissionOpen: Boolean,
    val capabilities: SafUploadCapabilities?, val page: SafUploadDirectoryPage?,
    val pickerRequest: SafUploadPickerRequest?, val pickerLaunchClaimed: Boolean, val resultSubmitted: Boolean,
    val capturedSize: Long?, val capturedSha256: String?, val sourceJoined: Boolean, val sourceAbsent: Boolean,
    val uploadIntent: SafUploadIntent?, val remoteOperation: Long?, val receipt: SafUploadReceipt?,
    val uncertainOperation: Long?, val remoteNotAdmitted: Boolean, val receiptForgotten: Boolean,
    val requesterClosure: FolderRequesterClosure?, val foregroundReleased: Boolean, val processJournalSettled: Boolean,
    val controllerTasksCompleted: Boolean, val stopRequested: Boolean, val failureClass: String?,
    val canPrepareSource: Boolean, val canConfirm: Boolean, val canReconcile: Boolean, val canDismiss: Boolean,
    val localBeginNotEntered: Boolean = false,
    val localSourceRetired: Boolean = sourceAbsent || sourceJoined,
)
internal data class SafUploadProcessSnapshot(val revision: Long, val operations: List<SafUploadProcessView>,
    val admissionReady: Boolean, val coldInventory: SafUploadColdInventory)
internal data class SafUploadProcessClosure(val snapshot: SafUploadProcessSnapshot, val settled: Boolean)
