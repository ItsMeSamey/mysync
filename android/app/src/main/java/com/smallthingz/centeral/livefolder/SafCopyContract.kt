package com.smallthingz.centeral.livefolder

import android.content.Intent
import android.net.Uri
import android.os.CancellationSignal
import org.json.JSONObject

internal const val SAF_COPY_READ_BYTES = 256 * 1024
internal fun copyId(value: String) = value.isNotEmpty() && value.length <= 128 && value.all {
    it in 'a'..'z' || it in 'A'..'Z' || it in '0'..'9' || it == '_' || it == '-'
}
internal fun copyHash(value: String) = value.matches(Regex("[0-9a-f]{64}"))

/** Every adapter call belongs to this original requester; no replacement session is permitted. */
internal data class SafCopyBinding(
    val owner: SafExportOwner, val peerAccount: String, val peerDevice: String, val resource: SafExportResource,
    val session: String, val exportId: String, val exportRevision: Long,
    val item: String, val operation: String,
) {
    init {
        require(listOf(session, exportId, item).all(::copyId))
        require(copyHash(peerAccount) && copyHash(peerDevice))
        require(exportRevision > 0 && operation.matches(Regex("[0-9a-f]{32}")))
    }
    fun json() = JSONObject().put("owner", owner.json()).put("peer_account", peerAccount).put("peer_device", peerDevice)
        .put("resource", resource.json()).put("session", session)
        .put("export_id", exportId).put("export_revision", exportRevision).put("item", item).put("operation", operation)
}
internal data class SafCopyOpened(val token: String, val item: String, val version: String, val size: Long) {
    init { require(listOf(token, item, version).all(::copyId) && size >= 0) }
    fun json() = JSONObject().put("token", token).put("item", item).put("version", version).put("size", size)
}
internal data class SafCopyComplete(val token: String, val version: String, val size: Long, val sha256: String, val eof: Boolean) {
    fun matches(opened: SafCopyOpened) = token == opened.token && version == opened.version && size == opened.size &&
        eof && copyHash(sha256)
    fun json() = JSONObject().put("token", token).put("version", version).put("size", size).put("sha256", sha256).put("eof", eof)
}
/** One complete bounded ReadCopy response; the adapter has validated every 8 KiB wire chunk. */
internal data class SafCopyRange(val offset: Long, val bytes: ByteArray)
internal data class SafCopyReply<T>(val requestId: Long, val value: T) {
    init { require(requestId > 0) }
}

/** The real SDK/JNI adapter must validate authenticated peer, registration, original binding,
 * request/sequence and output framing before returning. Wire sequence starts at 1 for each request;
 * only the complete request is acknowledged, after all its contiguous frames are validated.
 * cancel only interrupts the owned request; close never implies remote worker join. */
internal interface SafCopySource {
    val binding: SafCopyBinding
    fun open(signal: CancellationSignal, deadlineNanos: Long): SafCopyReply<SafCopyOpened>
    fun read(token: String, offset: Long, length: Int, signal: CancellationSignal, deadlineNanos: Long): SafCopyReply<SafCopyRange>
    fun finish(token: String, signal: CancellationSignal, deadlineNanos: Long): SafCopyReply<SafCopyComplete>
    fun acknowledge(requestId: Long)
    fun closeCopy(token: String, deadlineNanos: Long): Boolean
    fun cancel()
}

internal data class SafCopyPickerRequest(val binding: SafCopyBinding, val mime: String, val displayName: String) {
    init {
        require(mime.isNotBlank() && mime.length <= 128 && displayName.isNotBlank() && displayName.length <= 255)
        require(displayName.none { it == '/' || it == '\\' || it.isISOControl() })
    }
    fun intent() = Intent(Intent.ACTION_CREATE_DOCUMENT).addCategory(Intent.CATEGORY_OPENABLE)
        .setType(mime).putExtra(Intent.EXTRA_TITLE, displayName)
        .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION or Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION)
}

/** Closed and read-back observations are not atomicity, exclusive creation, or remote settlement. */
internal data class SafCopyDestinationEvidence(
    val uri: Uri, val size: Long, val sha256: String, val outputClosed: Boolean,
    val readbackMatched: Boolean, val durableProviderStorageUnproven: Boolean = true,
)
internal data class SafCopyJoined(
    val binding: SafCopyBinding, val destination: SafCopyDestinationEvidence?,
    val sourceComplete: SafCopyComplete?, val failureClass: String?, val cancelled: Boolean,
    val joinReceiptDurable: Boolean, val descriptorCloseDebt: Int,
)
internal data class SafCopySettlement(val finishAcknowledged: Boolean, val closeAcknowledged: Boolean, val failureClass: String?)

/** Historical local facts only. In particular these fields do not revalidate a present grant,
 * present document contents, native owner, or remote worker closure. */
internal data class SafCopyRecovery(
    val binding: SafCopyBinding, val phase: String, val selectedUri: Uri?, val stagedBytes: Long,
    val source: SafCopyOpened?, val completion: SafCopyComplete?, val destinationWriteEntered: Boolean,
    val outputClosed: Boolean, val readbackVerified: Boolean, val historicalWorkerJoined: Boolean,
    val finishAcknowledged: Boolean, val closeAcknowledged: Boolean, val sourceCleanupUnknown: Boolean,
)
