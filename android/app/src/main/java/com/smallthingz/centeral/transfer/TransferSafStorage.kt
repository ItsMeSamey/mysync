package com.smallthingz.centeral.transfer

import android.content.ContentValues
import android.content.ContentUris
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.ParcelFileDescriptor
import android.os.CancellationSignal
import android.os.Build
import android.os.Environment
import android.provider.MediaStore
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
import org.json.JSONArray
import java.util.UUID

internal const val MAX_RECEIVE_BATCH_CHUNKS = 16
private const val DOWNLOAD_PATH = "Download/MySync/"

internal fun collisionName(original: String, index: Int): String {
    require(validTransferFileName(original) && index >= 0)
    if (index == 0) return original
    val dot = original.lastIndexOf('.').takeIf { it > 0 } ?: original.length
    val suffix = " ($index)" + original.substring(dot)
    var base = original.substring(0, dot)
    while ((base + suffix).toByteArray(Charsets.UTF_8).size > 255) {
        require(base.isNotEmpty())
        base = base.dropLast(if (base.last().isLowSurrogate() && base.length > 1) 2 else 1)
    }
    return (base + suffix).also { require(validTransferFileName(it)) }
}
private fun copyStage(stage: File, output: java.io.OutputStream, stop: () -> Boolean) {
    FileInputStream(stage).use { input ->
        val buffer = ByteArray(MAX_TRANSFER_CHUNK)
        while (true) {
            checkCancellation(stop)
            val count = input.read(buffer)
            if (count < 0) break
            check(count > 0); output.write(buffer, 0, count)
        }
    }
}

internal data class PreparedOutgoing(val offer: TransferOffer, val stage: File)
internal data class SavedDocument(val uri: String, val displayName: String)
internal data class AutomaticReceiveAttempt(val session: String, val provider: String, val generation: Long)
internal data class AutomaticRecoveryResult(val saved: Int, val retained: Int)
internal data class SavedStageReclaimResult(val verifiedCopiesRetired: Int, val retiredBytes: Long,
    val retained: Int, val uncertain: Int)
internal sealed interface SavedReclaimStep {
    data object More : SavedReclaimStep
    data object Paused : SavedReclaimStep
    data class Complete(val result: SavedStageReclaimResult) : SavedReclaimStep
}
internal class PendingDocumentCommitException(val documentUri: String, cause: Throwable? = null) :
    IOException("The document save is not confirmed. It will only be checked, never automatically written again.", cause)

/** All destination paths remain opaque SAF URIs. Only private staging uses java.io.File. */
internal class SafTransferStorage(context: Context,
    private val retirementDiagnostic: (String) -> Unit = { android.util.Log.w("MySyncTransfer", "stage-retirement deferred: $it") },
    private val savedDestinationStat: (FileDescriptor) -> android.system.StructStat = { Os.fstat(it) },
    private val savedMediaVersion: (() -> String)? = null,
    private val syncProviderDescriptor: (FileDescriptor) -> Unit = { Os.fsync(it) }) {
    private val context = context.applicationContext
    private val resolver = this.context.contentResolver
    private val root = File(transferPrivateRoot(this.context), "file-transfers-v1")
    private val ioMonitor = Any()
    private var activeIo: OwnedIo? = null

    init { privateDirectory(root) }

    private fun noteRetirement(category: String) {
        try { retirementDiagnostic(category) } catch (_: Exception) { /* Diagnostics never change save outcome. */ }
    }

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

    // Sole caller is the serial transfer actor after exact authenticated
    // Complete, persisted completed selection and original operation settlement.
    // Original selected document is never opened or deleted here.
    fun retireCompletedOutgoing(prepared: PreparedOutgoing, stillCurrent: () -> Boolean) {
        val offer = prepared.offer
        val directory = File(root, "out-${offer.id}")
        val stage = File(directory, "stage.bin")
        try {
            check(stillCurrent() && prepared.stage == stage && Files.isDirectory(directory.toPath(), LinkOption.NOFOLLOW_LINKS))
            PrivateLock(directory).use {
                val saved = readJournal(File(directory, "journal.json"))
                check(saved.transferString("state") in setOf("prepared", "completed") &&
                    TransferOffer.fromJson(saved.getJSONObject("offer")) == offer)
                if (saved.transferString("state") != "completed")
                    writeJournal(directory, saved.put("state", "completed"))
                if (Files.exists(stage.toPath(), LinkOption.NOFOLLOW_LINKS)) {
                    if (retireExactPrivateStage(stage, offer, { !stillCurrent() }) { stillCurrent() })
                        syncPrivateDirectory(directory)
                }
            }
        } catch (_: Exception) {
            android.util.Log.w("MySyncTransfer", "Completed outgoing stage cleanup deferred")
        }
    }

    fun receive(binding: TransferBinding): ReceiveStage = ReceiveStage(binding)

    /**
     * One startup pass over app-private incoming journals, not shared Downloads.
     * Only an already authenticated Finish can enter allocating/allocated: the
     * complete stage hash was verified before the first reservation checkpoint.
     * No network session or sender completion is created by this local recovery.
     */
    fun recoverAutomaticReservations(owner: TransferOwner, appId: String,
        authorize: (TransferBinding, List<AutomaticReceiveAttempt>) -> String,
        stopped: () -> Boolean): AutomaticRecoveryResult {
        var savedCount = 0
        var retainedCount = 0
        Files.newDirectoryStream(root.toPath(), "in-*").use { directories ->
            for (entry in directories) {
                if (stopped()) break
                if (!entry.fileName.toString().matches(Regex("in-[0-9a-f]{64}")) ||
                    !Files.isDirectory(entry, LinkOption.NOFOLLOW_LINKS)) continue
                // Inspect identity metadata only; never touch another account's staged bytes.
                val saved = try { readJournal(entry.resolve("journal.json").toFile()) }
                    catch (_: Exception) { continue }
                val identity = saved.optJSONObject("binding") ?: continue
                if (identity.optString("local_account") != owner.accountId ||
                    identity.optString("peer_account") != owner.accountId ||
                    identity.optString("app_id") != appId) continue
                val raw = saved.optJSONObject("automatic") ?: continue
                if (raw.optString("kind") != "media" ||
                    raw.optString("phase") !in setOf("allocating", "allocated")) continue
                try {
                    val binding = TransferBinding.fromJson(identity)
                    check(entry.fileName.toString() == "in-${binding.storageKey()}")
                    // ReceiveStage holds the original exclusive storage lock and reloads
                    // the journal, so metadata from the directory scan is not authority.
                    ReceiveStage(binding, recoveryOnly = true).use { stage ->
                        if (stage.recoverAutomaticReservation(owner, appId, authorize, stopped)) savedCount++
                    }
                } catch (_: Exception) {
                    // Preserve the original marker/journal on any refusal. No paths,
                    // account identifiers or provider exception payloads enter logs.
                    retainedCount++
                }
            }
        }
        return AutomaticRecoveryResult(savedCount, retainedCount)
    }

    /**
     * Explicit owner-authorized local maintenance, never periodic/startup
     * polling. Unknown/malformed/pending/different account data is retained.
     * The result contains aggregate technical counts, never URI/path/name.
     */
    fun reclaimSavedDuplicates(owner: TransferOwner, appId: String,
        finalOwner: () -> Boolean = { true }, stillCurrent: () -> Boolean): SavedStageReclaimResult {
        var total = SavedStageReclaimResult(0, 0, 0, 0)
        Files.newDirectoryStream(root.toPath(), "in-*").use { directories ->
            for (entry in directories) {
                if (!stillCurrent()) break
                total = total.plus(reclaimOne(entry, owner, appId, stillCurrent, finalOwner))
            }
        }
        return total
    }

    private fun SavedStageReclaimResult.plus(other: SavedStageReclaimResult) =
        SavedStageReclaimResult(Math.addExact(verifiedCopiesRetired, other.verifiedCopiesRetired),
            Math.addExact(retiredBytes, other.retiredBytes), Math.addExact(retained, other.retained),
            Math.addExact(uncertain, other.uncertain))

    private fun reclaimOne(entry: java.nio.file.Path, owner: TransferOwner, appId: String,
        stillCurrent: () -> Boolean, finalOwner: () -> Boolean): SavedStageReclaimResult {
        val none = SavedStageReclaimResult(0, 0, 0, 0)
        if (!stillCurrent() || !entry.fileName.toString().matches(Regex("in-[0-9a-f]{64}")) ||
            !Files.isDirectory(entry, LinkOption.NOFOLLOW_LINKS)) return none
        val privateStage = entry.resolve("stage.bin")
        if (!Files.exists(privateStage, LinkOption.NOFOLLOW_LINKS)) return none
        return try {
            val saved = readJournal(entry.resolve("journal.json").toFile())
            val identity = saved.getJSONObject("binding")
            if (identity.transferString("local_account") != owner.accountId ||
                identity.transferString("app_id") != appId) return none
            if (saved.transferString("state") != "saved") return none.copy(retained = 1)
            check(Files.isRegularFile(privateStage, LinkOption.NOFOLLOW_LINKS))
            val binding = TransferBinding.fromJson(identity)
            check(entry.fileName.toString() == "in-${binding.storageKey()}")
            ReceiveStage(binding, recoveryOnly = true, savedMaintenanceOnly = true).use { stage ->
                val size = Files.size(privateStage)
                if (stillCurrent() && stage.retireHistoricalSavedDuplicate(finalOwner, stillCurrent))
                    SavedStageReclaimResult(1, size, 0, 0)
                else if (Files.exists(privateStage, LinkOption.NOFOLLOW_LINKS)) none.copy(retained = 1)
                else none.copy(uncertain = 1)
            }
        } catch (_: Exception) {
            if (Files.exists(privateStage, LinkOption.NOFOLLOW_LINKS)) none.copy(retained = 1)
            else none.copy(uncertain = 1)
        }
    }

    /** One explicit policy-version pass after verified original app/account/device
     * idle activation. Marker is tiny, private and durable; a completed marker
     * never opens the directory stream again. Unfinished process loss safely
     * restarts the single pass; already retired receipts have no body to hash.
     */
    fun beginSavedReclaim(owner: TransferOwner, appId: String, localDevice: String,
        stillCurrent: () -> Boolean): SavedReclaimCursor? {
        check(stillCurrent() && Regex("[0-9a-f]{64}").matches(owner.accountId) &&
            Regex("[0-9a-f]{64}").matches(localDevice))
        require(appId in setOf("com.smallthingz.centeral.files", "com.smallthingz.centeral.files.qa"))
        val key = transferSha256(listOf(appId, owner.accountId, localDevice).joinToString("\n").toByteArray(Charsets.UTF_8))
        val markerDir = File(root, "saved-reclaim-v1-$key").also(::privateDirectory)
        val lock = PrivateLock(markerDir)
        try {
            val marker = File(markerDir, "journal.json")
            if (Files.exists(marker.toPath(), LinkOption.NOFOLLOW_LINKS)) {
                val saved = readJournal(marker)
                check(saved.keys().asSequence().toSet() == setOf("schema","account","device","app","retired","bytes","retained","uncertain") &&
                    saved.get("schema") == 1 && saved.transferString("account") == owner.accountId &&
                    saved.transferString("device") == localDevice && saved.transferString("app") == appId &&
                    listOf("retired","bytes","retained","uncertain").all { saved.transferLong(it) >= 0 })
                lock.close()
                return null
            }
            check(stillCurrent())
            val directories = Files.newDirectoryStream(root.toPath(), "in-*")
            return try { SavedReclaimCursor(owner, appId, localDevice, markerDir, lock, directories) }
            catch (failure: Throwable) { directories.close(); throw failure }
        } catch (failure: Throwable) { lock.close(); throw failure }
    }

    inner class SavedReclaimCursor internal constructor(private val owner: TransferOwner,
        private val appId: String, private val localDevice: String, private val marker: File,
        private val lock: Closeable, private val directories: java.nio.file.DirectoryStream<java.nio.file.Path>) : Closeable {
        private val iterator = directories.iterator()
        private var pending: java.nio.file.Path? = null
        private var total = SavedStageReclaimResult(0, 0, 0, 0)
        private var closed = false

        fun step(stillCurrent: () -> Boolean, finalOwner: () -> Boolean): SavedReclaimStep {
            check(!closed)
            if (!stillCurrent()) return SavedReclaimStep.Paused
            // Skip receipt-only entries without opening any journal; only
            // one actual staged body is verified per worker task.
            while (pending == null && iterator.hasNext()) {
                val next = iterator.next()
                if (next.fileName.toString().matches(Regex("in-[0-9a-f]{64}")) &&
                    Files.isDirectory(next, LinkOption.NOFOLLOW_LINKS) &&
                    Files.exists(next.resolve("stage.bin"), LinkOption.NOFOLLOW_LINKS)) pending = next
                if (!stillCurrent()) return SavedReclaimStep.Paused
            }
            val entry = pending
            if (entry != null) {
                val result = reclaimOne(entry, owner, appId, stillCurrent, finalOwner)
                if (!stillCurrent() && result.verifiedCopiesRetired == 0 && result.uncertain == 0 &&
                    Files.exists(entry.resolve("stage.bin"), LinkOption.NOFOLLOW_LINKS)) return SavedReclaimStep.Paused
                total = total.plus(result); pending = null
                return SavedReclaimStep.More
            }
            if (!stillCurrent() || !finalOwner() || !stillCurrent()) return SavedReclaimStep.Paused
            // No completed marker until full iteration and final exact owner
            // recheck. Unsupported/changed/pending rows remain untouched and
            // are counted; later manual owner retry is always available.
            writeJournal(marker, JSONObject().put("schema", 1).put("account", owner.accountId)
                .put("device", localDevice).put("app", appId).put("retired", total.verifiedCopiesRetired)
                .put("bytes", total.retiredBytes).put("retained", total.retained).put("uncertain", total.uncertain))
            if (!stillCurrent()) {
                Files.delete(File(marker, "journal.json").toPath()); syncPrivateDirectory(marker)
                return SavedReclaimStep.Paused
            }
            return SavedReclaimStep.Complete(total).also { close() }
        }
        override fun close() {
            if (closed) return
            closed = true
            try { directories.close() } finally { lock.close() }
        }
    }

    /** Historical receipt only: never creates a stage or rereads the user's document. */
    fun hasCommittedReceipt(binding: TransferBinding): Boolean = committedReceipt(binding) != null

    fun committedReceipt(binding: TransferBinding): SavedDocument? {
        val directory = File(root, "in-${binding.storageKey()}")
        if (!Files.exists(directory.toPath(), LinkOption.NOFOLLOW_LINKS)) return null
        check(Files.isDirectory(directory.toPath(), LinkOption.NOFOLLOW_LINKS)) { "Invalid private transfer directory" }
        val file = File(directory, "journal.json")
        if (!Files.exists(file.toPath(), LinkOption.NOFOLLOW_LINKS)) return null
        val saved = readJournal(file)
        val automatic = checkedAutomatic(saved)
        check(TransferBinding.fromJson(saved.getJSONObject("binding")) == binding) { "Received transfer binding changed" }
        val offset = saved.transferLong("next_offset")
        check(offset in 0..binding.offer.size)
        val prefixHash = saved.transferString("prefix_sha256")
        check(Regex("[0-9a-f]{64}").matches(prefixHash))
        val state = saved.getString("state")
        check(state in setOf("receiving", "destination_selected", "commit_pending", "saved"))
        val uri = saved.optionalString("destination_uri")
        check((state == "receiving") == (uri == null))
        if (uri != null) requireReceiveDestination(Uri.parse(uri), automatic, saved.optionalString("destination_name"))
        if (state == "commit_pending" || state == "saved") {
            check(offset == binding.offer.size && prefixHash == binding.offer.sha256)
        }
        if (state != "saved") return null
        val name = checkNotNull(saved.optionalString("destination_name"))
        return SavedDocument(checkNotNull(uri), name)
    }

    inner class ReceiveStage internal constructor(private val binding: TransferBinding,
        recoveryOnly: Boolean = false, savedMaintenanceOnly: Boolean = false) : Closeable {
        private val directory = File(root, "in-${binding.storageKey()}").also {
            if (recoveryOnly) check(Files.isDirectory(it.toPath(), LinkOption.NOFOLLOW_LINKS))
            else privateDirectory(it)
        }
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
                    check(!recoveryOnly) { "Original recovery journal is unavailable" }
                    if (!stage.exists()) check(stage.createNewFile())
                    requirePrivateFile(stage)
                    check(stage.length() == 0L) { "Unjournaled received bytes must be preserved" }
                    FileOutputStream(stage, true).use { it.fd.sync() }
                    JSONObject().put("schema", 1).put("binding", binding.toJson())
                        .put("next_offset", 0L).put("prefix_sha256", transferSha256(ByteArray(0)))
                        .put("state", "receiving").put("destination_uri", JSONObject.NULL)
                        .put("destination_name", JSONObject.NULL).also { writeJournal(directory, it) }
                }
                val automatic = checkedAutomatic(journal)
                check(TransferBinding.fromJson(journal.getJSONObject("binding")) == binding) { "Received transfer binding changed" }
                check(nextOffset in 0..binding.offer.size)
                val state = journal.getString("state")
                check(state in setOf("receiving", "destination_selected", "commit_pending", "saved"))
                check((state == "receiving") == (destinationUri == null))
                if (destinationUri != null) requireReceiveDestination(Uri.parse(destinationUri), automatic, journal.optionalString("destination_name"))
                if (savedMaintenanceOnly) {
                    // Maintenance never appends or resumes bytes. Its final
                    // exact held-FD retirement proof hashes the body once;
                    // do not reread the same immutable stage just to open it.
                    check(recoveryOnly && state == "saved" && nextOffset == binding.offer.size &&
                        journal.transferString("prefix_sha256") == binding.offer.sha256)
                    requirePrivateFile(stage); check(stage.length() == nextOffset)
                    prefix = MessageDigest.getInstance("SHA-256")
                } else if (state == "saved" && !Files.exists(stage.toPath(), LinkOption.NOFOLLOW_LINKS)) {
                    // A saved receipt is the terminal authority. Resume/duplicate
                    // acknowledgment needs no private payload, and never recreates it.
                    check(nextOffset == binding.offer.size &&
                        journal.transferString("prefix_sha256") == binding.offer.sha256)
                    prefix = MessageDigest.getInstance("SHA-256")
                } else {
                    requirePrivateFile(stage)
                    check(stage.length() >= nextOffset) { "Checkpoint exceeds retained private bytes" }
                    if (recoveryOnly) check(stage.length() == nextOffset) { "Original recovery stage length differs" }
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
                }
            } catch (failure: Throwable) {
                lock.close()
                throw failure
            }
        }

        /** Caller must first match this result to its outstanding ACTION_CREATE_DOCUMENT token. */
        fun chooseNewDestination(uri: Uri, flags: Int): Unit = ioOperation { io ->
            checkOpen()
            check(!journal.has("automatic")) { "An automatic receive already owns this binding" }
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

        /** Persist original admission before accepting any network bytes; no public destination yet. */
        fun prepareAutomatic(owner: TransferOwner, session: String, localDevice: String,
            terminal: (String) -> Boolean) {
            checkOpen()
            check(owner.accountId == binding.localAccount && binding.peerAccount == binding.localAccount &&
                localDevice != binding.peerDevice && localDevice.matches(Regex("[0-9a-f]{64}")))
            require(session.isNotBlank() && session.length <= 256)
            val existing = checkedAutomatic(journal)
            val auto = existing ?: JSONObject().put("kind", if (destinationUri != null) "existing" else
                if (Build.VERSION.SDK_INT >= 29) "media" else "legacy")
                .put("marker", UUID.randomUUID().toString().replace("-", ""))
                .put("local_device", localDevice).put("phase", if (destinationUri != null) "existing" else "receiving")
                .put("attempts", JSONArray()).put("publish_name", JSONObject.NULL)
                .put("temp_dev", JSONObject.NULL).put("temp_ino", JSONObject.NULL)
            check(auto.transferString("local_device") == localDevice)
            val attempts = auto.getJSONArray("attempts")
            for (index in 0 until attempts.length()) {
                val previous = attempts.getJSONObject(index).transferString("session")
                check(previous != session) { "The original automatic Accept was already reserved; do not replay" }
                check(terminal(previous)) { "The previous original receive session has not retired" }
            }
            // Validate destination availability before admission, but allocate only after the complete hash.
            when (auto.transferString("kind")) {
                "media" -> check(Build.VERSION.SDK_INT >= 29 && Environment.getExternalStorageState() == Environment.MEDIA_MOUNTED)
                "legacy" -> legacyDownloads()
            }
            val next = JSONObject(auto.toString())
            next.getJSONArray("attempts").put(JSONObject().put("session", session).put("provider", owner.providerGeneration)
                .put("generation", owner.accountGeneration))
            checkpoint(copyJournal().put("schema", 2).put("automatic", next))
        }

        internal fun recoverAutomaticReservation(owner: TransferOwner, appId: String,
            authorize: (TransferBinding, List<AutomaticReceiveAttempt>) -> String,
            stopped: () -> Boolean): Boolean {
            checkOpen()
            check(binding.appId == appId && binding.localAccount == owner.accountId &&
                binding.peerAccount == owner.accountId)
            val auto = checkedAutomatic(journal) ?: return false
            if (auto.transferString("kind") != "media" ||
                auto.transferString("phase") !in setOf("allocating", "allocated")) return false
            check(nextOffset == binding.offer.size && journal.transferString("prefix_sha256") == binding.offer.sha256)
            checkCancellation(stopped)
            val attempts = auto.getJSONArray("attempts")
            val original = List(attempts.length()) { i ->
                val attempt = attempts.getJSONObject(i)
                AutomaticReceiveAttempt(attempt.transferString("session"), attempt.transferString("provider"),
                    attempt.transferLong("generation"))
            }
            val device = authorize(binding, original)
            check(device == auto.transferString("local_device") && device != binding.peerDevice) {
                "The original receive device changed"
            }
            checkCancellation(stopped)
            finish(stopped) // Rehashes actual staged bytes before exact-row publication.
            return true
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
            val automatic = checkedAutomatic(journal)
            if (automatic != null && automatic.transferString("kind") != "existing") {
                if (committed) return@ioOperation SavedDocument(checkNotNull(destinationUri), journal.getString("destination_name"))
                check(nextOffset == binding.offer.size && hashFile(stage, binding.offer.size, stop).second == binding.offer.sha256) {
                    "Received automatic file checksum differs or is incomplete"
                }
                return@ioOperation finishAutomatic(io, stop)
            }
            val uri = Uri.parse(destinationUri ?: error("Choose a new destination document first"))
            if (committed) return@ioOperation SavedDocument(uri.toString(), journal.getString("destination_name"))
            check(nextOffset == binding.offer.size) { "Transfer is incomplete" }
            check(hashFile(stage, binding.offer.size, stop).second == binding.offer.sha256) { "Received file checksum differs" }
            var destinationSynced = false
            var notSyncedReason = "generic-recovered-commit"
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
                        notSyncedReason = if (regular) "generic-initial-fsync" else "generic-initial-nonregular-or-stat"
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
                            try {
                                syncProviderDescriptor(descriptor.fileDescriptor)
                                destinationSynced = true
                            }
                            catch (error: ErrnoException) {
                                if (error.errno !in setOf(OsConstants.EINVAL, OsConstants.ENOSYS, OsConstants.EOPNOTSUPP)) throw error
                                notSyncedReason = "generic-initial-fsync errno=${error.errno}"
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
                // Generic SAF may be a pipe or decline fsync. Readback alone
                // does not prove durable storage; retain the private copy.
                if (destinationSynced) retireSavedStage(uri, io, stop)
                else noteRetirement(notSyncedReason)
                return@ioOperation SavedDocument(uri.toString(), name)
            } catch (failure: Throwable) {
                throw PendingDocumentCommitException(uri.toString(), failure)
            }
        }

        private fun automaticRecord() = checkNotNull(checkedAutomatic(journal))
        private fun autoCheckpoint(phase: String, edit: JSONObject.() -> Unit = {}, destination: Uri? = null,
            saved: Boolean = false, name: String? = null) {
            val auto = JSONObject(automaticRecord().toString()).put("phase", phase).apply(edit)
            val next = copyJournal().put("automatic", auto)
            if (destination != null) next.put("destination_uri", destination.toString())
                .put("destination_name", checkNotNull(name)).put("state", if (saved) "saved" else "commit_pending")
            checkpoint(next)
        }

        private fun finishAutomatic(io: OwnedIo, stop: () -> Boolean): SavedDocument {
            return if (automaticRecord().transferString("kind") == "media") {
                if (Build.VERSION.SDK_INT >= 29) finishMedia(io, stop)
                else error("The original scoped Downloads destination requires Android 10 or newer")
            } else finishLegacy(io, stop)
        }

        @androidx.annotation.RequiresApi(29)
        private fun finishMedia(io: OwnedIo, stop: () -> Boolean): SavedDocument {
            val pendingName = "mysync-${automaticRecord().transferString("marker")}.part"
            val fresh = automaticRecord().transferString("phase") == "receiving"
            if (fresh) autoCheckpoint("allocating")
            if (automaticRecord().transferString("phase") == "allocating") {
                checkCancellation(stop)
                // On recovery adopt only the one exact app-owned marker; absence
                // after an uncertain insert is not authorization to insert again.
                val pending = findMediaMarker(pendingName, io)
                val uri = if (pending != null) pending else {
                    check(fresh) { "The original Downloads reservation is not confirmed" }
                    resolver.insert(mediaCollection(), ContentValues().apply {
                        put(MediaStore.MediaColumns.DISPLAY_NAME, pendingName)
                        put(MediaStore.MediaColumns.MIME_TYPE, "application/octet-stream")
                        put(MediaStore.MediaColumns.RELATIVE_PATH, DOWNLOAD_PATH)
                        put(MediaStore.MediaColumns.IS_PENDING, 1)
                    }) ?: error("Downloads reservation unavailable")
                }
                val selected = mediaRow(uri, io)
                check(selected.pending && selected.name == pendingName) { "Downloads reservation identity changed" }
                // MediaStore may register the pending row without creating its backing file.
                // Record the exact owned URI before opening it; a read-only open of an
                // unmaterialized row fails even though reservation succeeded.
                autoCheckpoint("allocated", destination = uri, name = selected.name)
            }
            val uri = Uri.parse(checkNotNull(destinationUri))
            var row = mediaRow(uri, io)
            var phase = automaticRecord().transferString("phase")
            var verifiedInThisCall = false
            if (phase == "allocated") {
                check(row.pending && row.name == pendingName) { "Downloads reservation identity changed" }
                checkCancellation(stop)
                // Append is non-truncating and materializes a lazily inserted row. No
                // payload effect is possible until the durable writing checkpoint.
                // A crash after open but before that checkpoint can safely reopen the
                // same exact pending row; reject any non-empty or irregular descriptor.
                val descriptor = io.track(resolver.openFileDescriptor(uri, "wa", io.signal)
                    ?: error("Downloads stream unavailable"))
                io.track(ParcelFileDescriptor.AutoCloseOutputStream(descriptor)).use { output ->
                    val st = Os.fstat(descriptor.fileDescriptor)
                    check(OsConstants.S_ISREG(st.st_mode)) { "Downloads reservation is not a regular file" }
                    check(st.st_size == 0L) { "Downloads reservation is not empty; it will not be overwritten" }
                    checkCancellation(stop)
                    autoCheckpoint("writing")
                    copyStage(stage, output, stop); output.flush(); syncProviderDescriptor(descriptor.fileDescriptor)
                }
                phase = "writing"
            }
            if (phase == "writing") {
                // Recovery from an uncertain write reads only; never append again.
                check(row.pending && row.name == pendingName)
                checkReadback(openInput(uri, io), stop)
                autoCheckpoint("verified"); phase = "verified"; verifiedInThisCall = true
            }
            if (phase == "verified") {
                check(row.pending && row.name == pendingName)
                if (!verifiedInThisCall) checkReadback(openInput(uri, io), stop)
                checkCancellation(stop)
                // The native MediaStore renames this exact owned item, choosing a
                // unique display path if necessary. Never open any name-based target.
                autoCheckpoint("publishing")
                check(resolver.update(uri, ContentValues().apply {
                    put(MediaStore.MediaColumns.DISPLAY_NAME, binding.offer.fileName)
                    val extension = binding.offer.fileName.substringAfterLast('.', "").lowercase(java.util.Locale.ROOT)
                    put(MediaStore.MediaColumns.MIME_TYPE, android.webkit.MimeTypeMap.getSingleton()
                        .getMimeTypeFromExtension(extension) ?: "application/octet-stream")
                    put(MediaStore.MediaColumns.IS_PENDING, 0)
                }, null, null) == 1)
                phase = "publishing"
            }
            check(phase == "publishing")
            // Publication recovery is read-only and original URI-bound. The provider
            // may move the backing object on rename: verify the final published bytes.
            row = mediaRow(uri, io)
            check(!row.pending && row.name != pendingName && validTransferFileName(row.name)) { "Downloads publication is unconfirmed" }
            checkReadback(openInput(uri, io), stop)
            autoCheckpoint("published", destination = uri, saved = true, name = row.name)
            // A recovered "writing" checkpoint may predate the original
            // fsync. Demand a real final regular descriptor durability
            // barrier even on a recovered publication before retiring.
            retireSavedStage(uri, io, stop)
            return SavedDocument(uri.toString(), row.name)
        }

        private fun finishLegacy(io: OwnedIo, stop: () -> Boolean): SavedDocument {
            check(Build.VERSION.SDK_INT < 29)
            val root = legacyDownloads()
            val temp = File(root, ".mysync-${automaticRecord().transferString("marker")}.part")
            val fresh = automaticRecord().transferString("phase") == "receiving"
            if (fresh) autoCheckpoint("allocating")
            if (automaticRecord().transferString("phase") == "allocating") {
                checkCancellation(stop)
                if (fresh) {
                    val fd = Os.open(temp.path, OsConstants.O_CREAT or OsConstants.O_EXCL or OsConstants.O_WRONLY or OsConstants.O_NOFOLLOW, 384)
                    FileOutputStream(fd).use { it.fd.sync() }; syncPrivateDirectory(root)
                }
                val st = legacyStat(temp)
                check(st.st_size == 0L)
                autoCheckpoint("allocated", edit = { put("temp_dev", st.st_dev); put("temp_ino", st.st_ino) },
                    destination = Uri.fromFile(temp), name = temp.name)
            }
            val identity = automaticRecord()
            fun same(file: File): Boolean {
                val st = legacyStat(file)
                return st.st_dev == identity.transferLong("temp_dev") && st.st_ino == identity.transferLong("temp_ino")
            }
            check(same(temp))
            var phase = automaticRecord().transferString("phase")
            var verifiedInThisCall = false
            if (phase == "allocated") {
                check(legacyStat(temp).st_size == 0L); checkCancellation(stop); autoCheckpoint("writing")
                val fd = Os.open(temp.path, OsConstants.O_WRONLY or OsConstants.O_APPEND or OsConstants.O_NOFOLLOW, 0)
                FileOutputStream(fd).use { output ->
                    val st = Os.fstat(fd); check(st.st_dev == identity.transferLong("temp_dev") && st.st_ino == identity.transferLong("temp_ino") && st.st_size == 0L)
                    copyStage(stage, output, stop); output.fd.sync()
                }
                phase = "writing"
            }
            if (phase == "writing") {
                check(same(temp)); checkReadback(io.track(FileInputStream(temp)), stop)
                autoCheckpoint("verified"); phase = "verified"; verifiedInThisCall = true
            }
            if (phase == "verified") {
                if (!verifiedInThisCall) checkReadback(io.track(FileInputStream(temp)), stop)
                var index = 0
                while (true) {
                    checkCancellation(stop)
                    val target = File(root, collisionName(binding.offer.fileName, index++))
                    autoCheckpoint("publishing", edit = { put("publish_name", target.name) })
                    try {
                        // Hard-link publication is atomic and cannot replace an existing path.
                        // Unsupported emulated filesystems fail closed; no unsafe rename fallback.
                        Os.link(temp.path, target.path); syncPrivateDirectory(root)
                        break
                    } catch (failure: ErrnoException) {
                        if (failure.errno != OsConstants.EEXIST) throw failure
                        autoCheckpoint("verified", edit = { put("publish_name", JSONObject.NULL) })
                    }
                }
                phase = "publishing"
            }
            check(phase == "publishing")
            val name = automaticRecord().transferString("publish_name")
            check(validTransferFileName(name))
            val target = File(root, name)
            check(same(target)); checkReadback(io.track(FileInputStream(target)), stop)
            val uri = Uri.fromFile(target)
            autoCheckpoint("published", destination = uri, saved = true, name = name)
            // After durable publication retire only our exact temp hardlink; no user file is removed.
            if (same(temp)) { Os.remove(temp.path); syncPrivateDirectory(root) }
            retireSavedStage(uri, io, stop)
            return SavedDocument(uri.toString(), name)
        }

        // Called with the original private transfer owner lock, only after
        // a durable exact saved receipt and verified durable destination.
        // Cleanup failure never converts a successful save back into a write.
        // The extra retirement proof is separate from the established save
        // readback. A failure here retains the stage, not a failed/replayed save.
        // Hash, actual fsync, and pre/post identity MUST name one regular FD.
        private fun verifyAndSyncSavedDestination(uri: Uri, io: OwnedIo, stop: () -> Boolean, finalOwner: () -> Boolean): Boolean {
            var category = "destination-initial"
            try {
                fun verify(fd: FileDescriptor, input: FileInputStream): SavedDestinationProof {
                    category = "destination-fstat-before"
                    var before = savedDestinationStat(fd)
                    category = "destination-file-shape"
                    check(OsConstants.S_ISREG(before.st_mode) && before.st_size == binding.offer.size)
                    category = "destination-hash"
                    check(hashStream(input, binding.offer.size, stop).second == binding.offer.sha256)
                    category = "destination-stat-after-read"
                    val firstRead = savedDestinationStat(fd)
                    val readMask = savedIdentityMismatchMask(before, firstRead)
                    var witness: PublishedMediaWitness? = null
                    if (readMask != 0) {
                        category += " fields=" + savedIdentityMismatchFields(readMask)
                        // The native MediaStore/FUSE read can observe a delayed
                        // metadata ctime change after publication. ctime alone
                        // is not proof of harmlessness: require a new exact
                        // stable content proof on this same opened FD, once.
                        // Only our durable owned published Downloads row on a
                        // platform exposing row generation/version may use it.
                        val auto = checkedAutomatic(journal)
                        if (android.os.Build.VERSION.SDK_INT < 30 || readMask != SAVED_IDENTITY_CTIME ||
                            auto == null || auto.transferString("kind") != "media" ||
                            auto.transferString("phase") != "published") error("Saved destination identity changed")
                        category = "destination-ctime-row-before"
                        witness = ownedPublishedMediaWitness(uri, io)
                        checkCancellation(stop)
                        category = "destination-ctime-revalidation-seek"
                        check(input.channel.position(0).position() == 0L)
                        category = "destination-ctime-revalidation-hash"
                        check(hashStream(input, binding.offer.size, stop).second == binding.offer.sha256)
                        category = "destination-ctime-revalidation-stat"
                        val retryMask = savedIdentityMismatchMask(firstRead, savedDestinationStat(fd))
                        if (retryMask != 0) {
                            category += " fields=" + savedIdentityMismatchFields(retryMask)
                            error("Saved destination identity changed")
                        }
                        before = firstRead
                    }
                    category = "destination-fsync"
                    syncProviderDescriptor(fd)
                    category = "destination-stat-after-fsync"
                    val after = savedDestinationStat(fd)
                    val syncMask = savedIdentityMismatchMask(before, after)
                    if (syncMask != 0) {
                        category += " fields=" + savedIdentityMismatchFields(syncMask)
                        error("Saved destination identity changed")
                    }
                    checkCancellation(stop)
                    return SavedDestinationProof(after, witness)
                }
                if (uri.scheme == "file") {
                    val file = File(checkNotNull(uri.path))
                    category = "legacy-destination-identity"
                    val original = legacyStat(file)
                    val auto = automaticRecord()
                    check(original.st_dev == auto.transferLong("temp_dev") &&
                        original.st_ino == auto.transferLong("temp_ino"))
                    category = "legacy-destination-open"
                    val fd = Os.open(file.path, OsConstants.O_RDONLY or OsConstants.O_NOFOLLOW or PRIVATE_OPEN_CLOEXEC, 0)
                    io.track(FileInputStream(fd)).use { input ->
                        category = "legacy-destination-open-identity"
                        check(sameSavedIdentity(original, Os.fstat(input.fd)))
                        val exact = verify(input.fd, input)
                        category = "legacy-directory-fsync"
                        syncPrivateDirectory(checkNotNull(file.parentFile))
                        category = "destination-owner-recheck"
                        check(finalOwner()); checkCancellation(stop)
                        category = "legacy-destination-recheck"
                        check(sameSavedIdentity(exact.stat, legacyStat(file)))
                    }
                } else {
                    category = "destination-open-readonly"
                    val descriptor = io.track(resolver.openFileDescriptor(uri, "r", io.signal)
                        ?: throw IOException("Saved document unavailable"))
                    io.track(ParcelFileDescriptor.AutoCloseInputStream(descriptor)).use { input ->
                        val exact = verify(descriptor.fileDescriptor, input)
                        // Provider URI may have been remapped during fsync. A fresh
                        // read-only descriptor must still identify that same inode.
                        // No external provider compare-and-unlink is atomic; never
                        // claim a guarantee against later independent user edits.
                        category = "destination-reopen-readonly"
                        io.track(resolver.openFileDescriptor(uri, "r", io.signal)
                            ?: throw IOException("Saved document unavailable")).use { current ->
                            category = "destination-owner-recheck"
                            check(finalOwner()); checkCancellation(stop)
                            category = "destination-uri-identity"
                            val uriMask = savedIdentityMismatchMask(exact.stat, savedDestinationStat(current.fileDescriptor))
                            if (uriMask != 0) {
                                category += " fields=" + savedIdentityMismatchFields(uriMask)
                                error("Saved destination identity changed")
                            }
                            if (exact.media != null) {
                                // A changed MediaStore row/version, changed
                                // inode or later metadata change is not a
                                // durable proof even after the second hash.
                                category = "destination-ctime-row-after"
                                if (android.os.Build.VERSION.SDK_INT < 30) error("Saved destination identity changed")
                                check(ownedPublishedMediaWitness(uri, io) == exact.media)
                                category = "destination-ctime-final-fd"
                                check(sameSavedIdentity(exact.stat, savedDestinationStat(descriptor.fileDescriptor)) &&
                                    sameSavedIdentity(exact.stat, savedDestinationStat(current.fileDescriptor)))
                                checkCancellation(stop)
                            }
                        }
                    }
                }
                return true
            } catch (failure: Exception) {
                noteRetirement(retirementCategory(category, failure))
                return false
            }
        }

        @androidx.annotation.RequiresApi(30)
        private fun ownedPublishedMediaWitness(uri: Uri, io: OwnedIo): PublishedMediaWitness {
            val auto = checkNotNull(checkedAutomatic(journal))
            check(committed && auto.transferString("kind") == "media" &&
                auto.transferString("phase") == "published" && destinationUri == uri.toString())
            val expectedName = checkNotNull(journal.optionalString("destination_name"))
            check(validTransferFileName(expectedName))
            val id = ContentUris.parseId(uri)
            check(id > 0 && uri == ContentUris.withAppendedId(mediaCollection(), id))
            // Android docs require matching volume version before comparing
            // generation numbers. Query the original row only, not a path.
            fun version() = (savedMediaVersion?.invoke() ?: MediaStore.getVersion(context,
                MediaStore.VOLUME_EXTERNAL_PRIMARY)).also { check(it.isNotBlank()) }
            val before = version()
            val witness = resolver.query(MediaStore.setIncludePending(uri), arrayOf(
                android.provider.BaseColumns._ID, MediaStore.MediaColumns.DISPLAY_NAME,
                MediaStore.MediaColumns.IS_PENDING, MediaStore.MediaColumns.OWNER_PACKAGE_NAME,
                MediaStore.MediaColumns.RELATIVE_PATH, MediaStore.MediaColumns.GENERATION_ADDED,
                MediaStore.MediaColumns.GENERATION_MODIFIED, MediaStore.MediaColumns.IS_TRASHED), null, null, null, io.signal)
                ?.let(io::track)?.use { cursor ->
                    check(cursor.moveToFirst() &&
                        listOf(0, 2, 5, 6, 7).all { cursor.getType(it) == android.database.Cursor.FIELD_TYPE_INTEGER } &&
                        cursor.getLong(0) == id && cursor.getString(1) == expectedName &&
                        cursor.getInt(2) == 0 && cursor.getString(3) == context.packageName &&
                        cursor.getString(4) == DOWNLOAD_PATH && cursor.getInt(7) == 0)
                    val added = cursor.getLong(5); val modified = cursor.getLong(6)
                    check(added >= 0 && modified >= added && !cursor.moveToNext())
                    PublishedMediaWitness(before, added, modified)
                } ?: error("The original owned Downloads row is unavailable")
            check(version() == before)
            return witness
        }

        private fun retireSavedStage(uri: Uri, io: OwnedIo, stop: () -> Boolean, finalOwner: () -> Boolean = { true }): Boolean {
            check(committed && nextOffset == binding.offer.size &&
                journal.transferString("prefix_sha256") == binding.offer.sha256)
            var category = "private-stage-initial"
            try {
                if (!Files.exists(stage.toPath(), LinkOption.NOFOLLOW_LINKS)) return true
                if (!retireExactPrivateStage(stage, binding.offer, stop, { category = it }) {
                    verifyAndSyncSavedDestination(uri, io, stop, finalOwner)
                }) return false
                category = "private-stage-directory-fsync"
                syncPrivateDirectory(directory)
                return true
            } catch (failure: Exception) {
                noteRetirement(retirementCategory(category, failure))
                return false
            }
        }

        // Explicit maintenance only. Historical receipt checks remain pure
        // metadata and never trigger a document re-open or a write. This
        // reads only the exact original destination under ordinary app grants.
        internal fun retireHistoricalSavedDuplicate(finalOwner: () -> Boolean = { true }, stillCurrent: () -> Boolean): Boolean = ioOperation { io ->
            checkOpen()
            if (!committed || !stillCurrent()) return@ioOperation false
            if (!Files.exists(stage.toPath(), LinkOption.NOFOLLOW_LINKS)) return@ioOperation true
            requirePrivateFile(stage)
            val stop = { io.cancelled.get() || !stillCurrent() }
            val uri = Uri.parse(checkNotNull(destinationUri))
            retireSavedStage(uri, io, stop, finalOwner)
        }

        private fun checkReadback(input: java.io.InputStream, stop: () -> Boolean) {
            val actual = input.use { hashStream(it, binding.offer.size, stop) }
            check(actual.first == binding.offer.size && actual.second == binding.offer.sha256) { "Automatic destination readback differs" }
        }

        private fun checkOpen() { check(!closed && !poisoned) { "Close and reopen this transfer before continuing" } }
        private fun copyJournal(): JSONObject = JSONObject(journal.toString())
        private fun checkpoint(changed: JSONObject) {
            try { writeJournal(directory, changed); journal = changed }
            catch (failure: Throwable) { poisoned = true; throw failure }
        }
        override fun close() { if (!closed) { closed = true; lock.close() } }
    }

    private data class MediaRow(val name: String, val pending: Boolean)
    private data class PublishedMediaWitness(val volumeVersion: String, val added: Long, val modified: Long)
    private data class SavedDestinationProof(val stat: android.system.StructStat, val media: PublishedMediaWitness?)
    @androidx.annotation.RequiresApi(29)
    private fun mediaCollection(): Uri = MediaStore.Downloads.getContentUri(MediaStore.VOLUME_EXTERNAL_PRIMARY)
    @androidx.annotation.RequiresApi(29)
    @Suppress("DEPRECATION")
    private fun mediaRow(uri: Uri, io: OwnedIo): MediaRow {
        val id = ContentUris.parseId(uri)
        check(id >= 0 && uri == ContentUris.withAppendedId(mediaCollection(), id))
        return resolver.query(MediaStore.setIncludePending(uri), arrayOf(MediaStore.MediaColumns.DISPLAY_NAME, MediaStore.MediaColumns.IS_PENDING,
            MediaStore.MediaColumns.OWNER_PACKAGE_NAME, MediaStore.MediaColumns.RELATIVE_PATH), null, null, null, io.signal)
            ?.let(io::track)?.use { cursor ->
                check(cursor.moveToFirst() && cursor.getString(2) == context.packageName && cursor.getString(3) == DOWNLOAD_PATH)
                val row = MediaRow(cursor.getString(0), cursor.getInt(1) == 1)
                check(!cursor.moveToNext()); row
            } ?: error("The original owned Downloads row is unavailable")
    }
    @androidx.annotation.RequiresApi(29)
    @Suppress("DEPRECATION")
    private fun findMediaMarker(name: String, io: OwnedIo): Uri? {
        val collection = mediaCollection()
        val cursor = resolver.query(MediaStore.setIncludePending(collection), arrayOf(android.provider.BaseColumns._ID),
            "${MediaStore.MediaColumns.DISPLAY_NAME}=? AND ${MediaStore.MediaColumns.RELATIVE_PATH}=? AND ${MediaStore.MediaColumns.IS_PENDING}=1 AND ${MediaStore.MediaColumns.OWNER_PACKAGE_NAME}=?",
            arrayOf(name, DOWNLOAD_PATH, context.packageName), null, io.signal) ?: error("Downloads reservation lookup unavailable")
        return io.track(cursor).use {
            if (!it.moveToFirst()) null else ContentUris.withAppendedId(collection, it.getLong(0)).also { _ -> check(!it.moveToNext()) }
        }
    }
    // Android 9 has no scoped Downloads collection. Retain the file in the app-owned
    // external Download/MySync folder; never request broad legacy storage permission.
    private fun legacyDownloads(): File {
        val base = context.getExternalFilesDir(Environment.DIRECTORY_DOWNLOADS) ?: error("App Downloads storage is unavailable")
        val path = File(base, "MySync")
        check(path.isDirectory || path.mkdir()); check(path.canonicalFile == path.absoluteFile)
        return path
    }
    private fun legacyStat(file: File): android.system.StructStat {
        check(file.absoluteFile == file.canonicalFile && file.parentFile == legacyDownloads())
        return Os.lstat(file.path).also { check(OsConstants.S_ISREG(it.st_mode)) }
    }
    private fun requireReceiveDestination(uri: Uri, auto: JSONObject?, name: String?) {
        if (auto?.transferString("kind") == "legacy") {
            check(name != null && validTransferFileName(name))
            check(uri == Uri.fromFile(File(legacyDownloads(), name)))
        } else requireDocumentUri(uri)
    }
    private fun checkedAutomatic(saved: JSONObject): JSONObject? {
        val keys = setOf("schema", "binding", "next_offset", "prefix_sha256", "state", "destination_uri", "destination_name")
        val schema = saved.get("schema")
        check(schema == 1 || schema == 2)
        check(saved.keys().asSequence().toSet() == if (schema == 1) keys else keys + "automatic")
        if (schema == 1) return null
        val auto = saved.getJSONObject("automatic")
        check(auto.keys().asSequence().toSet() == setOf("kind", "marker", "local_device", "phase", "attempts", "publish_name", "temp_dev", "temp_ino"))
        check(auto.transferString("kind") in setOf("media", "legacy", "existing") && auto.transferString("marker").matches(Regex("[0-9a-f]{32}")) &&
            auto.transferString("local_device").matches(Regex("[0-9a-f]{64}")))
        check(auto.transferString("phase") in setOf("existing", "receiving", "allocating", "allocated", "writing", "verified", "publishing", "published"))
        val kind = auto.transferString("kind")
        val phase = auto.transferString("phase")
        val state = saved.transferString("state")
        val destination = saved.optionalString("destination_uri")
        if (kind == "existing") check(phase == "existing" && destination != null)
        else when (phase) {
            "receiving", "allocating" -> check(state == "receiving" && destination == null)
            "allocated", "writing", "verified", "publishing" -> check(state == "commit_pending" && destination != null)
            "published" -> check(state == "saved" && destination != null)
            else -> error("Invalid automatic publication phase")
        }
        val attempts = auto.getJSONArray("attempts"); val ids = hashSetOf<String>()
        check(attempts.length() > 0)
        for (i in 0 until attempts.length()) {
            val row = attempts.getJSONObject(i)
            check(row.keys().asSequence().toSet() == setOf("session", "provider", "generation"))
            val id = row.transferString("session")
            check(id.isNotBlank() && id.length <= 256 && ids.add(id) && row.transferString("provider").matches(Regex("[0-9a-f]{64}")))
            row.transferLong("generation")
        }
        return auto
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
// Exact same original predicate. Only failed static field categories are
// reported to diagnose provider-specific fstat behavior, never stat values.
private const val SAVED_IDENTITY_CTIME = 64
internal fun savedIdentityMismatchMask(a: android.system.StructStat, b: android.system.StructStat): Int {
    var mask = 0
    if (a.st_dev != b.st_dev) mask = mask or 1
    if (a.st_ino != b.st_ino) mask = mask or 2
    if (a.st_mode != b.st_mode) mask = mask or 4
    if (a.st_size != b.st_size) mask = mask or 8
    if (a.st_nlink <= 0 || b.st_nlink <= 0) mask = mask or 16
    if (a.st_mtim != b.st_mtim) mask = mask or 32
    if (a.st_ctim != b.st_ctim) mask = mask or SAVED_IDENTITY_CTIME
    return mask
}
internal fun savedIdentityMismatchFields(mask: Int): String = buildList {
    if ((mask and 1) != 0) add("dev")
    if ((mask and 2) != 0) add("ino")
    if ((mask and 4) != 0) add("mode")
    if ((mask and 8) != 0) add("size")
    if ((mask and 16) != 0) add("nlink_nonpositive")
    if ((mask and 32) != 0) add("mtime")
    if ((mask and 64) != 0) add("ctime")
}.joinToString("+")
private fun sameSavedIdentity(a: android.system.StructStat, b: android.system.StructStat): Boolean =
    savedIdentityMismatchMask(a, b) == 0

// The owned transfer lock is held by the caller. The private stage
// has no external writer; refuse any unexpected substitution anyway.
// Static technical category plus numeric errno only; no exception messages, URI, path,
// filename, account, device, payload or per-transfer identifier in diagnostic output.
private fun retirementCategory(category: String, failure: Exception): String = when (failure) {
    is CancellationException -> "owner-retired"
    is ErrnoException -> "$category errno=${failure.errno}"
    else -> category
}
private fun retireExactPrivateStage(file: File, offer: TransferOffer, stop: () -> Boolean,
    category: (String) -> Unit = {}, authorize: () -> Boolean): Boolean {
    category("private-stage-file-shape")
    requirePrivateFile(file)
    val original = Os.lstat(file.path)
    check(OsConstants.S_ISREG(original.st_mode) && original.st_size == offer.size)
    category("private-stage-open")
    val fd = Os.open(file.path, OsConstants.O_RDONLY or OsConstants.O_NOFOLLOW or
        OsConstants.O_NONBLOCK or PRIVATE_OPEN_CLOEXEC, 0)
    FileInputStream(fd).use { input ->
        category("private-stage-open-identity")
        check(sameSavedIdentity(original, Os.fstat(input.fd)))
        category("private-stage-hash")
        check(hashStream(input, offer.size, stop).second == offer.sha256)
        category("private-stage-stat-after-read")
        check(sameSavedIdentity(original, Os.fstat(input.fd)))
        checkCancellation(stop)
        // Hold the actual verified private FD across the final destination
        // proof/owner fence; no long stage hash occurs after that proof.
        if (!authorize()) return false
        category("private-stage-final-identity")
        check(sameSavedIdentity(original, Os.fstat(input.fd)))
        check(sameSavedIdentity(original, Os.lstat(file.path)))
        checkCancellation(stop)
        category("private-stage-unlink")
        Files.delete(file.toPath())
        return true
    }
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
