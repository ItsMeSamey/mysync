package com.smallthingz.centeral.transfer

import android.content.Intent
import android.net.Uri
import androidx.core.content.IntentCompat
import java.util.UUID
import java.util.concurrent.CompletableFuture
import org.json.JSONObject

internal data class ShareComposerOwner(val token: String, val taskId: Int)
internal enum class SharePickerKind { Source, Destination }
internal enum class SharedFileKind { Share, Source, Destination }
internal enum class SharedFilePhase { Pending, Preparing, Dispatching }

internal data class SharedFileSource(val uri: Uri, val flags: Int = Intent.FLAG_GRANT_READ_URI_PERMISSION) {
    init {
        requireSharedContentUri(uri)
        require(flags == Intent.FLAG_GRANT_READ_URI_PERMISSION) { "Shared files use read access only." }
    }
    override fun toString() = "SharedFileSource(content URI)"
}

/** This parser never queries metadata, opens content, or trusts sender-supplied recipient/owner fields. */
internal object SharedFileIntentParser {
    private fun clippedUris(intent: Intent): List<Uri>? = intent.clipData?.let { clip ->
        require(clip.itemCount > 0)
        List(clip.itemCount) { index ->
            val item = clip.getItemAt(index)
            require(item.intent == null)
            requireNotNull(item.uri)
        }
    }

    fun pickedDocuments(result: Intent): List<SharedFileSource> {
        require(result.selector == null && result.flags and Intent.FLAG_GRANT_READ_URI_PERMISSION != 0)
        val clipped = clippedUris(result)
        val uris = clipped ?: listOf(requireNotNull(result.data))
        require(result.data == null || result.data == uris.first())
        require(uris.toSet().size == uris.size)
        return uris.map { SharedFileSource(it) }
    }

    /** Validate the selection without a provider call per item on the Activity thread. */
    fun parseMultiple(intent: Intent): List<SharedFileSource> {
        require(intent.flags and Intent.FLAG_GRANT_READ_URI_PERMISSION != 0) {
            "The original app did not grant read access. Share the files again from that app."
        }
        return try {
            require(intent.action == Intent.ACTION_SEND_MULTIPLE && intent.selector == null && intent.data == null)
            val streams = IntentCompat.getParcelableArrayListExtra(intent, Intent.EXTRA_STREAM, Uri::class.java)
            require(!intent.hasExtra(Intent.EXTRA_STREAM) || streams != null)
            if (streams != null) require(streams.isNotEmpty())
            val clipped = clippedUris(intent)
            val uris = requireNotNull(streams ?: clipped)
            require(streams == null || clipped == null || streams == clipped)
            require(uris.toSet().size == uris.size)
            uris.map { SharedFileSource(it) }
        } catch (_: Exception) {
            throw IllegalArgumentException("This share does not contain a valid list of files. No files were imported.")
        }
    }

    fun parse(intent: Intent, canRead: (Uri) -> Boolean): SharedFileSource {
        try {
            require(intent.action == Intent.ACTION_SEND && intent.selector == null)
            require(intent.flags and Intent.FLAG_GRANT_READ_URI_PERMISSION != 0)
            val stream = IntentCompat.getParcelableExtra(intent, Intent.EXTRA_STREAM, Uri::class.java)
            require(!intent.hasExtra(Intent.EXTRA_STREAM) || stream != null)
            val clip = intent.clipData
            val clipped = if (clip == null) null else {
                require(clip.itemCount == 1)
                val item = clip.getItemAt(0)
                require(item.intent == null)
                requireNotNull(item.uri)
            }
            val uri = requireNotNull(stream ?: clipped)
            requireSharedContentUri(uri)
            require(stream == null || clipped == null || stream == clipped)
            require(intent.data == null || intent.data == uri)
            // Android may migrate a stream together with caption text/html into ClipData.
            // Captions are ignored, never displayed or treated as another source.
            require(canRead(uri))
            return SharedFileSource(uri)
        } catch (_: Exception) {
            // Neither provider URIs nor arbitrary parcelable/permission messages enter UI diagnostics.
            throw IllegalArgumentException("Share one file with temporary read access. No file was imported.")
        }
    }
}

internal data class PickedFileOrigin(val claimId: String, val route: DeviceSendSelection?, val readFlags: Int)

internal data class SharedFileSlot(
    val id: String,
    val kind: SharedFileKind,
    val phase: SharedFilePhase,
    val originalOwner: TransferOwner?,
    val invalidated: Boolean = false,
    val binding: String? = null,
    val recipient: TransferRecipient? = null,
    val sources: List<SharedFileSource> = emptyList(),
    val fileIndex: Int = 0,
    val previousTransferId: String? = null,
    val pickedOrigin: PickedFileOrigin? = null,
) {
    val source: SharedFileSource? get() = sources.getOrNull(fileIndex)
    val hasNextFile: Boolean get() = fileIndex < sources.lastIndex
    override fun toString() = "SharedFileSlot(kind=$kind, phase=$phase, invalidated=$invalidated)"
}

internal data class SharedFileSnapshot(
    val revision: Long,
    val busy: Boolean,
    val attached: Boolean,
    val finishing: Boolean,
    val slot: SharedFileSlot?,
    val cleanupPending: Boolean = false,
    val cleanupRunning: Boolean = false,
    val canRetryCleanup: Boolean = false,
)

internal data class SharedFileSend(val source: SharedFileSource, val owner: TransferOwner, val recipient: TransferRecipient) {
    override fun toString() = "SharedFileSend(original owner and selected recipient)"
}

/** A process-retained composer claim, not a transport, URI grant or durable transfer record. */
internal class SharedFileInbox {
    private data class OwnerRecord(val owner: ShareComposerOwner, var finishing: Boolean = false)
    private enum class Cleanup { None, Running, Failed, Unconfirmed }
    private data class Held(val owner: ShareComposerOwner, val slot: SharedFileSlot, val cleanup: Cleanup = Cleanup.None)
    private data class Subscription(val owner: ShareComposerOwner, val listener: (SharedFileSnapshot) -> Unit)
    private val lock = Any()
    private val owners = linkedMapOf<String, OwnerRecord>()
    private val listeners = linkedMapOf<Any, Subscription>()
    private var held: Held? = null
    private var revision = 0L

    fun createOwner(taskId: Int): ShareComposerOwner = change {
        require(taskId >= 0) { "This activity has no share task." }
        ShareComposerOwner(nonce(), taskId).also { owners[it.token] = OwnerRecord(it) }
    }

    /** The token must come from this Activity's saved state, never from Intent extras. */
    fun restoreOwner(token: String, taskId: Int): ShareComposerOwner? = synchronized(lock) {
        owners[token]?.takeIf { it.owner.taskId == taskId && !it.finishing }?.owner
    }

    fun snapshot(owner: ShareComposerOwner): SharedFileSnapshot = synchronized(lock) { snapshotLocked(owner) }

    /** Delivery can occur on an original future's thread; posted UI updates must compare revision. */
    fun subscribe(owner: ShareComposerOwner, listener: (SharedFileSnapshot) -> Unit): AutoCloseable {
        val key = Any()
        val initial = synchronized(lock) {
            requireActive(owner)
            listeners[key] = Subscription(owner, listener)
            snapshotLocked(owner)
        }
        notifyListener(listener, initial)
        return AutoCloseable { synchronized(lock) { listeners.remove(key) } }
    }

    fun receive(owner: ShareComposerOwner, source: SharedFileSource, originalOwner: TransferOwner?): String =
        receiveMultiple(owner, listOf(source), originalOwner)

    fun receiveMultiple(owner: ShareComposerOwner, sources: List<SharedFileSource>, originalOwner: TransferOwner?): String = change {
        requireActive(owner)
        requireEmpty()
        require(sources.isNotEmpty())
        val id = nonce()
        held = Held(owner, SharedFileSlot(id, SharedFileKind.Share, SharedFilePhase.Pending, originalOwner,
            sources = sources.toList()))
        id
    }

    fun claimPicker(owner: ShareComposerOwner, kind: SharePickerKind, binding: String,
        originalOwner: TransferOwner, preparing: Boolean = false): String = change {
        requireActive(owner)
        requireEmpty()
        requirePickerBinding(binding, originalOwner)
        val saved = JSONObject(binding)
        check(!saved.has("share_claim")) { "A new file selection cannot adopt an earlier claim." }
        val id = nonce()
        saved.put("share_claim", id)
        held = Held(owner, SharedFileSlot(id,
            if (kind == SharePickerKind.Source) SharedFileKind.Source else SharedFileKind.Destination,
            if (preparing) SharedFilePhase.Preparing else SharedFilePhase.Pending, originalOwner, binding = saved.toString()))
        id
    }

    fun updatePicker(owner: ShareComposerOwner, id: String, binding: String) = change {
        val current = requireHeld(owner, id)
        check(current.kind != SharedFileKind.Share && current.phase != SharedFilePhase.Dispatching) { "That file selection was already consumed." }
        requirePickerBinding(binding, checkNotNull(current.originalOwner))
        check(JSONObject(binding).opt("share_claim") == id) { "The original file selection claim changed." }
        check(current.phase == SharedFilePhase.Preparing || binding == current.binding) { "The original file selection cannot be replaced." }
        // Attaching the exact native destination token is allowed even after Activity.finish;
        // its original future must still be able to abandon that reservation and settle.
        held = Held(owner, current.copy(binding = binding, phase = SharedFilePhase.Pending))
    }

    fun consumePicker(owner: ShareComposerOwner, id: String, forCleanup: Boolean = false): String = change {
        val current = requireHeld(owner, id)
        check(current.kind != SharedFileKind.Share && current.phase != SharedFilePhase.Dispatching) { "That file selection was already consumed." }
        if (!forCleanup) {
            requireActive(owner)
            check(!current.invalidated) { "The account changed. This file selection cannot be used." }
        }
        held = Held(owner, current.copy(phase = SharedFilePhase.Dispatching))
        checkNotNull(current.binding)
    }

    fun reviewPickedSources(owner: ShareComposerOwner, id: String, currentOwner: TransferOwner,
        recipient: TransferRecipient, route: DeviceSendSelection?, sources: List<SharedFileSource>, flags: Int) = change {
        requireActive(owner)
        val current = requireHeld(owner, id)
        check(current.kind == SharedFileKind.Source && current.phase == SharedFilePhase.Pending && !current.invalidated)
        check(current.originalOwner == currentOwner && sources.isNotEmpty())
        val readFlags = flags and (Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION)
        require(readFlags and Intent.FLAG_GRANT_READ_URI_PERMISSION != 0)
        held = Held(owner, current.copy(kind = SharedFileKind.Share, recipient = recipient, sources = sources.toList(),
            pickedOrigin = PickedFileOrigin(id, route, readFlags)))
    }

    fun selectRecipient(owner: ShareComposerOwner, id: String, currentOwner: TransferOwner,
        recipient: TransferRecipient, eligible: Set<TransferRecipient>) = change {
        requireActive(owner)
        val current = requireHeld(owner, id)
        check(current.kind == SharedFileKind.Share && current.phase == SharedFilePhase.Pending) { "That shared file was already consumed." }
        check(!current.invalidated && (current.originalOwner == null || current.originalOwner == currentOwner)) {
            "The account changed. Cancel this review and share the file again."
        }
        check(recipient in eligible) { "Choose a currently connected recipient." }
        check(current.pickedOrigin == null || current.recipient == recipient) { "This selection belongs to its original recipient." }
        held = Held(owner, current.copy(originalOwner = currentOwner, recipient = recipient))
    }

    fun consumeShare(owner: ShareComposerOwner, id: String, currentOwner: TransferOwner,
        eligible: Set<TransferRecipient>, canRead: (Uri) -> Boolean): SharedFileSend {
        val source = synchronized(lock) { checkNotNull(requireHeld(owner, id).source) }
        val readable = try { canRead(source.uri) } catch (_: Exception) { false }
        return change {
            requireActive(owner)
            val current = requireHeld(owner, id)
            check(current.kind == SharedFileKind.Share && current.phase == SharedFilePhase.Pending) { "That shared file was already consumed." }
            check(!current.invalidated && current.originalOwner == currentOwner) {
                "The account changed. Cancel this review and share the file again."
            }
            val recipient = checkNotNull(current.recipient) { "Choose a recipient before sending." }
            check(recipient in eligible) { "The selected recipient is no longer available." }
            check(readable) { "Read access expired. Share the file again." }
            check(current.source == source) { "The shared file changed." }
            held = Held(owner, current.copy(phase = SharedFilePhase.Dispatching))
            SharedFileSend(source, currentOwner, recipient)
        }
    }

    /** Latches owner drift; returning to the same account must not reactivate a stale draft. */
    fun observeTransferOwner(currentOwner: TransferOwner?) {
        val delivery = synchronized(lock) {
            val current = held ?: return
            if (current.slot.invalidated || current.slot.originalOwner == null || current.slot.originalOwner == currentOwner) return
            check(revision < Long.MAX_VALUE) { "File review state is exhausted. Restart Centeral after cleanup." }
            held = current.copy(slot = current.slot.copy(invalidated = true))
            revision++
            listeners.values.map { it.listener to snapshotLocked(it.owner) }
        }
        delivery.forEach { (listener, value) -> notifyListener(listener, value) }
    }

    /** Cleanup is local token abandonment only; no Send/Accept operation is retried. */
    fun beginDestinationCleanup(owner: ShareComposerOwner, id: String): Boolean = change {
        val current = held
        if (current == null || current.owner != owner || current.slot.id != id ||
            current.slot.kind != SharedFileKind.Destination || current.slot.phase != SharedFilePhase.Dispatching ||
            current.cleanup !in setOf(Cleanup.None, Cleanup.Failed)) false
        else { held = current.copy(cleanup = Cleanup.Running); true }
    }

    fun destinationCleanupFailed(owner: ShareComposerOwner, id: String, knownFailure: Boolean) = change {
        val current = held
        if (current?.owner == owner && current.slot.id == id && current.slot.kind == SharedFileKind.Destination &&
            current.cleanup == Cleanup.Running) {
            held = current.copy(cleanup = if (knownFailure) Cleanup.Failed else Cleanup.Unconfirmed)
        }
    }

    /** A new Activity may retry only a confirmed failed abandonment of the exact original local token. */
    fun retryDestinationCleanup(abandon: (TransferOwner, String) -> CompletableFuture<Unit>): Boolean {
        val saved = change {
            val current = held
            if (current == null || current.cleanup != Cleanup.Failed) null
            else {
                check(current.slot.kind == SharedFileKind.Destination && current.slot.phase == SharedFilePhase.Dispatching)
                val original = checkNotNull(current.slot.originalOwner)
                val token = JSONObject(checkNotNull(current.slot.binding)).getString("token")
                held = current.copy(cleanup = Cleanup.Running)
                Triple(current, original, token)
            }
        } ?: return false
        val (original, transferOwner, token) = saved
        try {
            abandon(transferOwner, token).whenComplete { _, failure ->
                if (failure == null) complete(original.owner, original.slot.id)
                else destinationCleanupFailed(original.owner, original.slot.id, knownFailure = true)
            }
        } catch (_: Exception) { destinationCleanupFailed(original.owner, original.slot.id, knownFailure = false) }
        return true
    }

    /** Capture once at original controller retirement admission, before its worker is joined. */
    fun destinationClaim(original: TransferOwner): String? = synchronized(lock) {
        held?.slot?.takeIf { it.kind == SharedFileKind.Destination && it.originalOwner == original }?.id
    }

    /** Joined original local capability retires the picker; session/history errors remain independent. */
    fun retiredDestination(original: TransferOwner, claim: String?, outcome: TransferRuntimeRetirement): Boolean {
        if (claim == null || !outcome.workerJoined || !outcome.foregroundReleased) return false
        val delivery = synchronized(lock) {
            val current = held ?: return false
            if (current.slot.id != claim || current.slot.kind != SharedFileKind.Destination || current.slot.originalOwner != original) return false
            // At exhaustion retain the reservation rather than interrupting runtime retirement.
            if (revision == Long.MAX_VALUE) return false
            held = null
            forgetFinished(current.owner)
            revision++
            listeners.values.map { it.listener to snapshotLocked(it.owner) }
        }
        delivery.forEach { (listener, value) -> notifyListener(listener, value) }
        return true
    }

    /** Called only after the original submission/abandon future settles, not when UI disappears. */
    fun complete(owner: ShareComposerOwner, id: String, nextAfter: String? = null): Boolean = change {
        val current = held
        if (current == null || current.owner != owner || current.slot.id != id || current.slot.phase != SharedFilePhase.Dispatching) false
        else {
            val sent = current.slot
            held = if (sent.kind == SharedFileKind.Share && nextAfter != null && !sent.invalidated &&
                sent.hasNextFile && owners[owner.token]?.finishing == false) {
                Held(owner, sent.copy(id = nonce(), phase = SharedFilePhase.Pending,
                    fileIndex = sent.fileIndex + 1, previousTransferId = nextAfter))
            } else null
            forgetFinished(owner)
            true
        }
    }

    fun cancel(owner: ShareComposerOwner, id: String): Boolean = change {
        val current = held
        if (current == null || current.owner != owner || current.slot.id != id || current.slot.phase == SharedFilePhase.Dispatching ||
            current.slot.kind == SharedFileKind.Destination) false
        else { held = null; forgetFinished(owner); true }
    }

    /** Never call for configuration recreation. Destination/dispatch debt keeps its original owner. */
    fun finalDestroy(owner: ShareComposerOwner) = change {
        val record = owners[owner.token]?.takeIf { it.owner == owner } ?: return@change
        record.finishing = true
        listeners.entries.removeAll { it.value.owner == owner }
        val current = held?.takeIf { it.owner == owner }
        if (current != null && current.slot.phase != SharedFilePhase.Dispatching && current.slot.kind != SharedFileKind.Destination) held = null
        forgetFinished(owner)
    }

    private fun requireEmpty() {
        check(held == null) { "Finish or cancel the existing file selection before importing another file." }
    }
    private fun requireActive(owner: ShareComposerOwner) {
        check(owners[owner.token]?.let { it.owner == owner && !it.finishing } == true) { "This file review is no longer active." }
    }
    private fun requireHeld(owner: ShareComposerOwner, id: String): SharedFileSlot {
        val current = checkNotNull(held) { "This file selection is no longer owned by this activity." }
        check(current.owner == owner && current.slot.id == id) { "This file selection is no longer owned by this activity." }
        return current.slot
    }
    private fun forgetFinished(owner: ShareComposerOwner) {
        if (held?.owner != owner && owners[owner.token]?.finishing == true) owners.remove(owner.token)
    }
    private fun snapshotLocked(owner: ShareComposerOwner): SharedFileSnapshot {
        val record = owners[owner.token]?.takeIf { it.owner == owner }
        return SharedFileSnapshot(revision, held != null, record != null, record?.finishing == true,
            held?.takeIf { it.owner == owner }?.slot,
            cleanupPending = held?.cleanup?.let { it != Cleanup.None } == true,
            cleanupRunning = held?.cleanup == Cleanup.Running,
            canRetryCleanup = held?.cleanup == Cleanup.Failed)
    }
    private fun <T> change(action: () -> T): T {
        val result: T
        val delivery: List<Pair<(SharedFileSnapshot) -> Unit, SharedFileSnapshot>>
        synchronized(lock) {
            check(revision < Long.MAX_VALUE) { "File review state is exhausted. Restart Centeral after cleanup." }
            result = action()
            revision++
            delivery = listeners.values.map { it.listener to snapshotLocked(it.owner) }
        }
        delivery.forEach { (listener, value) -> notifyListener(listener, value) }
        return result
    }
    private fun notifyListener(listener: (SharedFileSnapshot) -> Unit, value: SharedFileSnapshot) {
        try { listener(value) } catch (_: Exception) { /* UI subscription failure never replays a consumed claim. */ }
    }
    private fun nonce() = UUID.randomUUID().toString().replace("-", "")
}

internal object ProcessSharedFileInbox { val instance = SharedFileInbox() }

private fun requireSharedContentUri(uri: Uri) {
    require(uri.scheme == "content" && uri.isHierarchical && !uri.authority.isNullOrBlank() && uri.toString().length <= 8192) {
        "Share a readable content document."
    }
}

private fun requirePickerBinding(binding: String, owner: TransferOwner) {
    try {
        require(binding.toByteArray(Charsets.UTF_8).size <= 65536)
        val value = JSONObject(binding)
        val generation = value.get("generation")
        require(generation is Long || generation is Int)
        require(value.get("account") == owner.accountId && (generation as Number).toLong() == owner.accountGeneration &&
            value.get("provider") == owner.providerGeneration)
    } catch (_: Exception) {
        throw IllegalArgumentException("The original file selection binding is invalid.")
    }
}
