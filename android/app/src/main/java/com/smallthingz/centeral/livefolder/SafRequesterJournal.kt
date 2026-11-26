package com.smallthingz.centeral.livefolder

import android.content.Context
import android.system.Os
import com.smallthingz.centeral.transfer.syncPrivateDirectory
import java.io.File
import java.io.FileOutputStream
import java.nio.channels.FileChannel
import java.nio.channels.FileLock
import java.nio.file.Files
import java.nio.file.LinkOption
import java.nio.file.StandardOpenOption
import org.json.JSONObject

/** Original operation intent is durable before any session dispatch. A lost write return poisons
 * this owner; no new nonce, rewrite, or cold endpoint substitution resolves that uncertainty. */
internal class SafRequesterJournal(context: Context, private val binding: String) {
    private val root = File(context.noBackupFilesDir, "shared-folders-requesters-v1")
    private val nonce = JSONObject(binding).getJSONObject("owner").text("nonce")
    private val directory = File(root, nonce)
    private var channel: FileChannel? = null
    private var lock: FileLock? = null
    private var state: JSONObject? = null
    private var uncertain = false
    private var released = false
    private var noEffectClosed = false
    init { require(nonce.matches(Regex("[0-9a-f]{32}"))) }
    @Synchronized fun initialize() {
        check(state == null && channel == null && !uncertain && !released)
        if (!root.exists()) {
            Files.createDirectories(root.toPath())
            syncPrivateDirectory(root.parentFile!!)
        }
        check(root.isDirectory && !Files.isSymbolicLink(root.toPath()))
        val target = directory.toPath()
        check(Files.notExists(target, LinkOption.NOFOLLOW_LINKS)) { "Original requester journal already exists; no replacement owner" }

        // All requester publishers reserve the same staging name for a given nonce.
        // An interrupted preparation keeps that reservation outside cold inventory.
        val staging = File(root.parentFile, "shared-folders-requester-preparing-$nonce")
        Files.createDirectory(staging.toPath())
        try {
            // A prior owner may have published between our first check and reservation.
            check(Files.notExists(target, LinkOption.NOFOLLOW_LINKS))
            channel = FileChannel.open(File(staging, "owner.lock").toPath(),
                StandardOpenOption.CREATE_NEW, StandardOpenOption.WRITE)
            lock = checkNotNull(channel!!.tryLock()) { "Original requester journal is already owned" }
            val prepared = JSONObject().put("version",1).put("binding",JSONObject(binding)).put("phase","prepared")
                .put("pending",JSONObject.NULL).put("local_session_closed",false).put("operation_retired",false)
            writeReceipt(staging, prepared)
            // Both parents are in noBackupFilesDir. Publish by same-filesystem rename
            // while we own the nonce. Fail on an existing destination, even an empty one.
            check(Files.notExists(target, LinkOption.NOFOLLOW_LINKS))
            Os.rename(staging.path, directory.path)
            syncPrivateDirectory(root)
            syncPrivateDirectory(root.parentFile!!)
            state = prepared
            uncertain = false
        } catch (failure: Throwable) {
            try { closeWithoutNativeEffect() } catch (closeFailure: Throwable) { failure.addSuppressed(closeFailure) }
            throw failure
        }
    }
    private fun save(value: JSONObject) {
        writeReceipt(directory, value)
        state=value;uncertain=false
    }
    private fun writeReceipt(destination: File, value: JSONObject) {
        check(!uncertain && !released && lock?.isValid == true)
        val bytes=value.toString().toByteArray(Charsets.UTF_8);check(bytes.size<=65536)
        val next=File(destination,"receipt.next");check(!Files.isSymbolicLink(next.toPath()))
        uncertain=true
        FileOutputStream(next).use { it.write(bytes);it.fd.sync() }
        Os.rename(next.path,File(destination,"receipt.json").path);syncPrivateDirectory(destination)
    }
    @Synchronized fun record(phase: String, update: (JSONObject)->Unit = {}) {
        val next=JSONObject(checkNotNull(state).toString()).put("phase",phase);update(next);save(next)
    }
    @Synchronized fun snapshot(): JSONObject? = state?.let { JSONObject(it.toString()).put("receipt_uncertain",uncertain) }
    @Synchronized fun isHealthy() = state != null && !uncertain && !released && lock?.isValid == true
    @Synchronized fun closeAfterSettled() {
        check(!uncertain && state?.getBoolean("local_session_closed")==true && state?.getBoolean("operation_retired")==true)
        lock?.release();lock=null
        channel?.close();channel=null
        released=true
    }
    @Synchronized fun closureRecorded() = released && !uncertain && state?.optString("phase")=="settled"
    /** Called only when the retained caller proves no native owner/command ever existed. Keep
     * any incomplete local receipt on disk; this does not assert a Provider retirement. */
    @Synchronized fun closeWithoutNativeEffect() {
        if(noEffectClosed) return
        var failure: Throwable?=null
        if(isHealthy()) try { record("no_native_effect") } catch(error: Throwable) { failure=error }
        try { lock?.release();lock=null } catch(error: Throwable) {
            if(failure==null) failure=error else failure.addSuppressed(error)
        }
        try { channel?.close();channel=null } catch(error: Throwable) {
            if(failure==null) failure=error else failure.addSuppressed(error)
        }
        failure?.let { throw it }
        released=true;noEffectClosed=true
    }
    /** Local handle release alone does not establish a durable no-native receipt. */
    @Synchronized fun noEffectClosureRecorded() = noEffectClosed && released && !uncertain && state?.let {
        it.opt("phase")=="no_native_effect" && it.has("pending") && it.isNull("pending") &&
            it.opt("local_session_closed")==false && it.opt("operation_retired")==false
    }==true
}
