package com.smallthingz.centeral.network

import android.system.Os
import android.system.OsConstants
import com.smallthingz.centeral.transfer.PRIVATE_OPEN_CLOEXEC
import com.smallthingz.centeral.transfer.syncPrivateDirectory
import org.json.JSONObject
import java.io.File
import java.io.FileInputStream
import java.io.FileOutputStream

/** App-private record publication with checked rename; AtomicFile.finishWrite only logs failures. */
internal object VpnJournalStorage {
    private const val MAX_BYTES = 65_536
    fun read(file: File, validate: (JSONObject) -> Unit, replacement: (JSONObject, JSONObject) -> Unit): JSONObject? {
        recover(file, validate, replacement)
        return readOwned(file)?.let { (_, bytes) -> parse(bytes).also(validate) }
    }
    fun write(file: File, value: JSONObject, immutable: Boolean, validate: (JSONObject) -> Unit, replacement: (JSONObject, JSONObject) -> Unit) {
        validate(value); recover(file, validate, replacement)
        val expected = value.toString().toByteArray(Charsets.UTF_8); require(expected.size <= MAX_BYTES)
        val existing = readOwned(file)
        if (existing != null) {
            val saved = parse(existing.second); validate(saved)
            if (saved.sameJson(value)) { syncFile(file); syncDirectory(checkNotNull(file.parentFile)); return }
            check(!immutable) { "Original VPN receipt differs and was preserved" }
            replacement(saved, value)
        }
        val next = File(file.path + ".next")
        val fd = Os.open(next.path, OsConstants.O_WRONLY or OsConstants.O_CREAT or OsConstants.O_EXCL or OsConstants.O_NOFOLLOW or PRIVATE_OPEN_CLOEXEC, 0x180)
        FileOutputStream(fd).use { stream -> stream.write(expected); stream.fd.sync() }
        // Os.rename reports errors. Complete staging is retained after failure for exact reconciliation.
        Os.rename(next.path, file.path)
        syncDirectory(checkNotNull(file.parentFile))
        check(readOwned(file)?.second?.contentEquals(expected) == true) { "VPN record publication is unconfirmed" }
    }
    private fun recover(file: File, validate: (JSONObject) -> Unit, replacement: (JSONObject, JSONObject) -> Unit) {
        check(!File(file.path + ".bak").exists() && !File(file.path + ".new").exists()) {
            "An older journal publication requires reconciliation; its files were preserved"
        }
        val next = File(file.path + ".next")
        val staged = readOwned(next) ?: return
        val candidate = try { parse(staged.second) } catch (_: Exception) { null }
        if (candidate == null) {
            // This file was never published, so its update could not authorize JNI dispatch.
            // Preserve the exact failed bytes; never truncate or silently discard them.
            syncFile(next)
            val failed = File(file.path + ".failed-" + VpnWire.nonce())
            check(!failed.exists()); Os.rename(next.path, failed.path); syncDirectory(checkNotNull(file.parentFile)); return
        }
        validate(candidate) // unknown schema/identity stays untouched
        readOwned(file)?.let { (_, bytes) ->
            val old = parse(bytes); validate(old); replacement(old, candidate)
        }
        syncFile(next)
        Os.rename(next.path, file.path)
        syncDirectory(checkNotNull(file.parentFile))
        check(readOwned(file)?.second?.contentEquals(staged.second) == true)
    }
    fun syncDirectory(directory: File) {
        syncPrivateDirectory(directory)
    }
    fun syncExisting(file: File) {
        check(readOwned(file) != null); syncFile(file); syncDirectory(checkNotNull(file.parentFile))
    }
    private fun syncFile(file: File) {
        val fd = Os.open(file.path, OsConstants.O_RDONLY or OsConstants.O_NOFOLLOW or PRIVATE_OPEN_CLOEXEC, 0)
        try { checked(Os.fstat(fd)); Os.fsync(fd) } finally { Os.close(fd) }
    }
    private fun readOwned(file: File): Pair<Long, ByteArray>? {
        val fd = try { Os.open(file.path, OsConstants.O_RDONLY or OsConstants.O_NOFOLLOW or PRIVATE_OPEN_CLOEXEC or OsConstants.O_NONBLOCK, 0) }
            catch (failure: android.system.ErrnoException) { if (failure.errno == OsConstants.ENOENT) return null else throw failure }
        val before = try { Os.fstat(fd).also(::checked) } catch (failure: Throwable) {
            try { Os.close(fd) } catch (closeFailure: Throwable) { failure.addSuppressed(closeFailure) }
            throw failure
        }
        return FileInputStream(fd).use { stream ->
            val output = java.io.ByteArrayOutputStream(); val buffer = ByteArray(4096)
            while (true) { val count = stream.read(buffer); if (count < 0) break
                check(output.size() + count <= MAX_BYTES); output.write(buffer, 0, count) }
            val after = Os.fstat(stream.fd); checked(after)
            val bytes = output.toByteArray()
            check(before.st_size == after.st_size && before.st_mtime == after.st_mtime && bytes.size.toLong() == after.st_size)
            before.st_ino to bytes
        }
    }
    private fun checked(stat: android.system.StructStat) {
        check(stat.st_uid == Os.getuid() && (stat.st_mode and OsConstants.S_IFMT) == OsConstants.S_IFREG &&
            (stat.st_mode and 0xfff) == 0x180 && stat.st_nlink == 1L && stat.st_size in 0..MAX_BYTES.toLong()) {
            "VPN journal record is not a bounded owned private regular file"
        }
    }
    private fun parse(bytes: ByteArray): JSONObject {
        val text = bytes.toString(Charsets.UTF_8)
        require(text.toByteArray(Charsets.UTF_8).contentEquals(bytes)) { "VPN journal is not valid UTF-8" }
        return JSONObject(text)
    }
}
