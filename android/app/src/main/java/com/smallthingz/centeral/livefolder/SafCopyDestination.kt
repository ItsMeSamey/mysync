package com.smallthingz.centeral.livefolder

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.CancellationSignal
import android.os.ParcelFileDescriptor
import android.provider.DocumentsContract
import android.system.Os
import com.smallthingz.centeral.transfer.syncPrivateDirectory
import java.io.File
import java.io.FileInputStream
import java.io.FileOutputStream
import java.nio.file.Files
import java.security.MessageDigest
import org.json.JSONObject

/** One fresh, app-private operation directory. No recovery path reopens a destination for writing. */
internal class SafCopyDestination private constructor(
    private val context: Context, val request: SafCopyPickerRequest, internal val directory: File,
    private var journal: JSONObject,
) {
    private var receiptUncertain = false
    private val retainedDescriptors = mutableListOf<ParcelFileDescriptor>()
    internal val descriptorCloseDebt: Int get() = synchronized(retainedDescriptors) { retainedDescriptors.size }
    private val resolver get() = context.contentResolver
    internal val stage get() = File(directory, "payload")
    val binding get() = request.binding

    @Synchronized fun snapshot(): JSONObject = JSONObject(journal.toString())

    private fun save(next: JSONObject) {
        check(!receiptUncertain) { "Original receipt durability is unresolved" }
        val bytes = next.toString().toByteArray(Charsets.UTF_8)
        check(bytes.size <= 32768)
        val temporary = File(directory, "receipt.next")
        check(!Files.isSymbolicLink(temporary.toPath()))
        receiptUncertain = true
        FileOutputStream(temporary).use { it.write(bytes); it.fd.sync() }
        Os.rename(temporary.path, File(directory, "receipt.json").path)
        syncPrivateDirectory(directory)
        journal = next
        receiptUncertain = false
    }
    @Synchronized internal fun record(phase: String, update: (JSONObject) -> Unit = {}) {
        val next = snapshot().put("phase", phase)
        update(next)
        save(next)
    }

    /** Caller delivers only the result of the original registered CREATE_DOCUMENT launcher.
     * The request equality is checked before any permission or provider operation. A provider can
     * return an existing document: accepting this result authorizes replacing that exact document. */
    @Synchronized fun selected(original: SafCopyPickerRequest, resultCode: Int, result: Intent?, current: () -> Boolean): Boolean {
        check(original == request && journal.getString("phase") == "picker_pending")
        check(current()) { "Copy owner changed" }
        if (resultCode != Activity.RESULT_OK) { record("picker_cancelled"); return false }
        record("result_received") { it.put("returned_uri", result?.data?.toString() ?: JSONObject.NULL)
            .put("returned_flags", result?.flags ?: 0) }
        val uri = requireNotNull(result?.data)
        val flags = requireNotNull(result).flags
        require(uri.scheme == "content" && DocumentsContract.isDocumentUri(context, uri))
        require(flags and Intent.FLAG_GRANT_WRITE_URI_PERMISSION != 0)
        require(flags and Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION != 0)
        // Write was required above; retain read only when the original result also offered it.
        // Spell out the allowed modes so ContentResolver's flag contract remains lint-visible.
        val modes = if (flags and Intent.FLAG_GRANT_READ_URI_PERMISSION != 0)
            Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION
        else Intent.FLAG_GRANT_WRITE_URI_PERMISSION
        val prior = resolver.persistedUriPermissions.singleOrNull { it.uri == uri }
        val priorModes = (if (prior?.isReadPermission == true) Intent.FLAG_GRANT_READ_URI_PERMISSION else 0) or
            (if (prior?.isWritePermission == true) Intent.FLAG_GRANT_WRITE_URI_PERMISSION else 0)
        record("grant_pending") { it.put("uri", uri.toString()).put("result_flags", flags).put("modes", modes).put("prior_modes", priorModes) }
        check(current()) { "Copy owner changed" }
        resolver.takePersistableUriPermission(uri, modes)
        requireGrant(uri, modes)
        check(current()) { "Copy owner changed" }
        record("selected")
        return true
    }

    private fun requireGrant(uri: Uri, modes: Int) {
        val grant = resolver.persistedUriPermissions.singleOrNull { it.uri == uri }
        check(grant != null && grant.isWritePermission &&
            (modes and Intent.FLAG_GRANT_READ_URI_PERMISSION == 0 || grant.isReadPermission)) { "Original destination permission is unavailable" }
    }
    private fun <S : java.io.Closeable, T> ownedDescriptor(uri: Uri, mode: String, signal: CancellationSignal,
        stream: (ParcelFileDescriptor) -> S, body: (S) -> T): T {
        val descriptor = resolver.openFileDescriptor(uri, mode, signal) ?: error("Destination descriptor unavailable")
        synchronized(retainedDescriptors) { retainedDescriptors += descriptor }
        var openedStream: S? = null
        var failure: Throwable? = null
        try {
            val actualStream = stream(descriptor)
            openedStream = actualStream
            return body(actualStream)
        } catch (caught: Throwable) { failure = caught; throw caught }
        finally {
            try {
                if (openedStream != null) openedStream.close() else descriptor.close()
                synchronized(retainedDescriptors) { retainedDescriptors.remove(descriptor) }
            } catch (closeFailure: Throwable) {
                if (failure == null) throw closeFailure else failure.addSuppressed(closeFailure)
            }
        }
    }
    /** Explicit descriptor cleanup after worker join; never opens or writes the destination. */
    internal fun closeRetainedDescriptors() {
        val owned = synchronized(retainedDescriptors) { retainedDescriptors.toList() }
        var failure: Throwable? = null
        owned.forEach { descriptor ->
            try {
                descriptor.close()
                synchronized(retainedDescriptors) { retainedDescriptors.remove(descriptor) }
            } catch (caught: Throwable) { if (failure == null) failure = caught else failure!!.addSuppressed(caught) }
        }
        failure?.let { throw it }
    }
    @Synchronized internal fun opened(value: SafCopyOpened) {
        check(journal.getString("phase") == "selected" && value.item == binding.item)
        check(!stage.exists()) { "Unjournaled stage is retained" }
        FileOutputStream(stage).use { it.fd.sync() }
        syncPrivateDirectory(directory)
        record("receiving") { it.put("opened", value.json()).put("offset", 0L) }
    }
    @Synchronized internal fun append(offset: Long, bytes: ByteArray) {
        check(journal.getString("phase") == "receiving" && offset == journal.getLong("offset"))
        check(bytes.isNotEmpty() && bytes.size <= SAF_COPY_READ_BYTES && offset <= Long.MAX_VALUE - bytes.size)
        check(offset + bytes.size <= journal.getJSONObject("opened").getLong("size"))
        check(!Files.isSymbolicLink(stage.toPath()) && stage.length() == offset)
        FileOutputStream(stage, true).use { it.write(bytes); it.fd.sync() }
        record("receiving") { it.put("offset", offset + bytes.size) }
    }
    internal fun verifySource(opened: SafCopyOpened, completion: SafCopyComplete, checkActive: () -> Unit) {
        check(completion.matches(opened)) { "Source completion does not match original copy" }
        check(stage.length() == completion.size && snapshot().getLong("offset") == completion.size)
        val digest = FileInputStream(stage).use { hashExact(it, completion.size, checkActive) }
        check(digest == completion.sha256) { "Source digest differs from staged bytes" }
        record("source_verified") { it.put("completion", completion.json()) }
    }

    /** Only one write attempt. Failure leaves the original document and stage untouched by cleanup.
     * wt requests replacement, not atomic publication, exclusive creation or durable provider sync. */
    internal fun writeSelected(completion: SafCopyComplete, signal: CancellationSignal, checkActive: () -> Unit): SafCopyDestinationEvidence {
        val saved = snapshot()
        check(saved.getString("phase") == "source_verified" && !saved.optBoolean("write_entered", false))
        val uri = Uri.parse(saved.getString("uri"))
        val modes = saved.getInt("modes")
        checkActive()
        requireGrant(uri, modes)
        record("write_pending") { it.put("write_entered", true) }
        checkActive()
        ownedDescriptor(uri, "wt", signal, { ParcelFileDescriptor.AutoCloseOutputStream(it) }) { output ->
            FileInputStream(stage).use { input ->
                val writtenDigest = MessageDigest.getInstance("SHA-256")
                val buffer = ByteArray(8192)
                var remaining = completion.size
                while (remaining > 0) {
                    checkActive()
                    val count = input.read(buffer, 0, minOf(remaining, buffer.size.toLong()).toInt())
                    check(count > 0) { "Staged copy is truncated" }
                    output.write(buffer, 0, count)
                    writtenDigest.update(buffer, 0, count)
                    remaining -= count
                }
                check(input.read() == -1) { "Staged copy gained a suffix" }
                checkActive()
                check(writtenDigest.digest().joinToString("") { "%02x".format(it.toInt() and 255) } == completion.sha256) {
                    "Staged bytes changed during destination write"
                }
                output.flush()
            }
        }
        record("output_closed") { it.put("output_closed", true) }
        checkActive()
        val readback = modes and Intent.FLAG_GRANT_READ_URI_PERMISSION != 0
        if (readback) {
            requireGrant(uri, modes)
            val actual = ownedDescriptor(uri, "r", signal, { ParcelFileDescriptor.AutoCloseInputStream(it) }) {
                hashExact(it, completion.size, checkActive)
            }
            check(actual == completion.sha256) { "Destination readback differs" }
        }
        checkActive()
        record(if (readback) "readback_verified" else "output_closed_unverified") { it.put("readback_verified", readback) }
        return SafCopyDestinationEvidence(uri, completion.size, completion.sha256, true, readback)
    }

    companion object {
        fun create(context: Context, request: SafCopyPickerRequest): SafCopyDestination {
            val parent = File(context.noBackupFilesDir, "live-folder-copy")
            if (!parent.exists()) check(parent.mkdir())
            check(parent.canonicalFile == parent.absoluteFile && !Files.isSymbolicLink(parent.toPath()))
            val directory = File(parent, request.binding.operation)
            check(directory.mkdir()) { "Copy operation already exists; inspect its original receipt" }
            syncPrivateDirectory(parent)
            val store = SafCopyDestination(context.applicationContext, request, directory, JSONObject())
            store.record("picker_pending") { it.put("schema", 1).put("binding", request.binding.json())
                .put("mime", request.mime).put("display_name", request.displayName) }
            return store
        }
        /** Read-only recovery. A prior write_pending/error is not permission to truncate again.
         * Retained grants, source token and payload remain for exact-owner reconciliation. */
        fun inspect(context: Context, original: SafCopyPickerRequest): JSONObject {
            val directory = File(File(context.noBackupFilesDir, "live-folder-copy"), original.binding.operation)
            check(directory.canonicalFile == directory.absoluteFile && !Files.isSymbolicLink(directory.toPath()))
            val file = File(directory, "receipt.json")
            check(!Files.isSymbolicLink(file.toPath()) && file.length() in 1..32768)
            val saved = JSONObject(file.readText())
            check(saved.get("schema") == 1 && saved.getJSONObject("binding").toString() == original.binding.json().toString())
            check(saved.getString("mime") == original.mime && saved.getString("display_name") == original.displayName)
            return saved
        }
        fun recover(context: Context, original: SafCopyPickerRequest): SafCopyRecovery {
            val saved = inspect(context, original)
            fun text(j: JSONObject, key: String) = (j.get(key) as? String) ?: error("Invalid copy receipt text")
            fun count(j: JSONObject, key: String): Long {
                val value = j.get(key)
                check(value is Long || value is Int)
                return (value as Number).toLong().also { check(it >= 0) }
            }
            fun flag(key: String): Boolean = if (!saved.has(key)) false else
                (saved.get(key) as? Boolean) ?: error("Invalid copy receipt flag")
            val phase = text(saved, "phase")
            check(phase in setOf("picker_pending", "picker_cancelled", "result_received", "grant_pending", "selected",
                "open_pending", "receiving", "source_verified", "write_pending", "output_closed", "readback_verified",
                "output_closed_unverified", "interrupted", "worker_joined", "source_settlement_pending", "source_settled"))
            val opened = if (saved.has("opened")) saved.getJSONObject("opened").let {
                SafCopyOpened(text(it, "token"), text(it, "item"), text(it, "version"), count(it, "size"))
            } else null
            check(opened == null || opened.item == original.binding.item)
            val completion = if (saved.has("completion")) saved.getJSONObject("completion").let {
                SafCopyComplete(text(it, "token"), text(it, "version"), count(it, "size"), text(it, "sha256"),
                    (it.get("eof") as? Boolean) ?: error("Invalid EOF receipt"))
            } else null
            check(completion == null || opened != null && completion.matches(opened))
            val offset = if (saved.has("offset")) count(saved, "offset") else 0L
            check(opened == null && offset == 0L || opened != null && offset <= opened.size)
            return SafCopyRecovery(original.binding, phase, if (saved.has("uri")) Uri.parse(text(saved, "uri")) else null,
                offset, opened, completion, flag("write_entered"), flag("output_closed"), flag("readback_verified"),
                flag("worker_joined"), flag("finish_acknowledged"), flag("close_acknowledged"),
                flag("open_entered") && !flag("close_acknowledged"))
        }
    }
}

internal fun hashExact(input: java.io.InputStream, size: Long, checkActive: () -> Unit): String {
    val digest = MessageDigest.getInstance("SHA-256")
    val buffer = ByteArray(8192)
    var remaining = size
    while (remaining > 0) {
        checkActive()
        val count = input.read(buffer, 0, minOf(buffer.size.toLong(), remaining).toInt())
        check(count > 0) { "Copy is truncated" }
        digest.update(buffer, 0, count)
        remaining -= count
    }
    checkActive()
    check(input.read() == -1) { "Copy has an unexpected suffix" }
    return digest.digest().joinToString("") { "%02x".format(it.toInt() and 255) }
}
