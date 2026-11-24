package com.smallthingz.centeral.livefolder

import android.system.ErrnoException
import android.system.Os
import android.system.OsConstants
import android.system.StructStat
import com.smallthingz.centeral.transfer.PRIVATE_OPEN_CLOEXEC
import com.smallthingz.centeral.transfer.syncPrivateDirectory
import java.io.File
import java.io.FileDescriptor

/** The original process journal owns the directory lock and the single live stage reservation.
 * checkHeld permits cleanup after Stop but never substitutes a new account or directory owner. */
internal interface SafUploadStageJournal {
    val claim: SafUploadSourceClaim
    val directory: File
    fun checkHeld()
    fun creating(leaf: String, maxBytes: Long)
    fun detached()
    fun disposed()
}

/** Actual private-file operations, with a narrow deterministic failure port for owned tests. */
internal interface SafUploadStageIo {
    fun open(path: String, flags: Int, mode: Int): FileDescriptor = Os.open(path, flags, mode)
    fun stat(fd: FileDescriptor): StructStat = Os.fstat(fd)
    fun stat(path: String): StructStat = Os.lstat(path)
    fun write(fd: FileDescriptor, buffer: ByteArray, offset: Int, count: Int): Int = Os.write(fd, buffer, offset, count)
    fun read(fd: FileDescriptor, buffer: ByteArray, offset: Int, count: Int, position: Long): Int = Os.pread(fd, buffer, offset, count, position)
    fun sync(fd: FileDescriptor) = Os.fsync(fd)
    fun close(fd: FileDescriptor) = Os.close(fd)
    fun unlink(path: String) = Os.remove(path)
    fun syncDirectory(directory: File) = syncPrivateDirectory(directory)
}

/** One bounded, early-unlinked stage. No source bytes are read while a named stage exists.
 * The writer closes before capture publication; only the original readonly FD serves chunks.
 * Capture join and stage retirement are separate facts. No finalizer deletes or acknowledges debt. */
internal class SafUploadSourceStage(
    private val journal: SafUploadStageJournal,
    val maxBytes: Long,
    private val io: SafUploadStageIo = object : SafUploadStageIo {},
) {
    val claim = journal.claim
    val leaf = "source-stage-${claim.pickerId}.tmp"
    private val file = File(journal.directory, leaf)
    private var directoryIdentity: StructStat? = null
    private var identity: StructStat? = null
    private var writer: FileDescriptor? = null
    private var reader: FileDescriptor? = null
    private var writerCloseFailed = false
    private var readerCloseFailed = false
    private var started = false
    private var createAttempted = false
    private var unlinked = false
    private var directorySynced = false
    private var detached = false
    private var sealed = false
    @Volatile private var retired = false
    private var written = 0L

    init { require(maxBytes in 0..SAF_UPLOAD_MAX_BYTES.toLong()); require(copyId(claim.pickerId)) }

    private fun same(a: StructStat, b: StructStat) = a.st_dev == b.st_dev && a.st_ino == b.st_ino
    private fun originalDirectory() {
        journal.checkHeld()
        val actual = io.stat(journal.directory.path)
        check(OsConstants.S_ISDIR(actual.st_mode) && journal.directory.canonicalFile == journal.directory.absoluteFile)
        directoryIdentity?.let { check(same(it, actual)) { "Original source stage directory changed" } }
    }
    private fun originalNamedEmpty() {
        originalDirectory()
        val original = checkNotNull(identity) { "No original stage identity authorizes removal" }
        val named = io.stat(file.path)
        check(OsConstants.S_ISREG(named.st_mode) && same(original, named) && named.st_nlink == 1L && named.st_size == 0L) {
            "Original empty source stage changed; cleanup remains retained"
        }
    }

    @Synchronized fun prepare() {
        check(!started && !retired); started = true
        originalDirectory(); directoryIdentity = io.stat(journal.directory.path)
        journal.creating(leaf, maxBytes)
        originalDirectory()
        createAttempted = true
        writer = io.open(file.path, OsConstants.O_RDWR or OsConstants.O_CREAT or OsConstants.O_EXCL or
            OsConstants.O_NOFOLLOW or OsConstants.O_NONBLOCK or PRIVATE_OPEN_CLOEXEC, 0x180)
        val original = io.stat(checkNotNull(writer))
        check(OsConstants.S_ISREG(original.st_mode) && original.st_size == 0L && original.st_nlink == 1L)
        identity = original
        reader = io.open(file.path, OsConstants.O_RDONLY or OsConstants.O_NOFOLLOW or
            OsConstants.O_NONBLOCK or PRIVATE_OPEN_CLOEXEC, 0)
        check(same(original, io.stat(checkNotNull(reader)))) { "Source stage readonly descriptor changed" }
        originalNamedEmpty()
        io.unlink(file.path); unlinked = true
        io.syncDirectory(journal.directory); directorySynced = true
        originalDirectory()
        check(io.stat(checkNotNull(writer)).st_nlink == 0L && io.stat(checkNotNull(reader)).st_nlink == 0L)
        journal.detached(); detached = true
    }

    @Synchronized fun append(buffer: ByteArray, count: Int) {
        check(detached && !sealed && !retired && !writerCloseFailed)
        require(count in 1..buffer.size && count <= 64 * 1024)
        check(count.toLong() <= maxBytes - written) { "Source exceeds the live upload limit" }
        var offset = 0
        while (offset < count) {
            val n = io.write(checkNotNull(writer), buffer, offset, count - offset)
            check(n in 1..count - offset) { "Stage made no bounded write progress" }
            written += n; offset += n
        }
    }

    private fun closeWriter() {
        check(!writerCloseFailed) { "Original stage writer close remains uncertain" }
        val fd = writer ?: return
        try { io.close(fd); writer = null }
        catch (caught: Throwable) { writerCloseFailed = true; throw caught }
    }
    private fun closeReader() {
        check(!readerCloseFailed) { "Original stage reader close remains uncertain" }
        val fd = reader ?: return
        try { io.close(fd); reader = null }
        catch (caught: Throwable) { readerCloseFailed = true; throw caught }
    }

    @Synchronized fun seal(expectedSize: Long) {
        check(detached && !sealed && !retired && written == expectedSize)
        val writeFd = checkNotNull(writer)
        val readFd = checkNotNull(reader)
        val info = io.stat(writeFd)
        check(same(checkNotNull(identity), info) && info.st_size == expectedSize && info.st_nlink == 0L)
        io.sync(writeFd)
        closeWriter()
        val readInfo = io.stat(readFd)
        check(same(checkNotNull(identity), readInfo) && readInfo.st_size == expectedSize && readInfo.st_nlink == 0L)
        sealed = true
    }

    @Synchronized fun chunk(offset: Long, length: Int): ByteArray {
        check(sealed && !retired && writer == null && !readerCloseFailed)
        require(offset >= 0 && length in 1..SAF_UPLOAD_CHUNK_BYTES && offset <= written - length)
        val out = ByteArray(length)
        var done = 0
        while (done < length) {
            val n = io.read(checkNotNull(reader), out, done, length - done, offset + done)
            check(n in 1..length - done) { "Retained source stage ended before its recorded size" }
            done += n
        }
        return out
    }

    /** Call only after the original capture and sender have actually joined. A failed close
     * is sticky: the descriptor may already have closed, so blindly retrying its integer is unsafe. */
    @Synchronized fun dispose(): Boolean {
        if (retired) return true
        journal.checkHeld()
        var failure: Throwable? = null
        fun attempt(action: () -> Unit) {
            try { action() } catch (caught: Throwable) {
                val prior = failure
                if (prior == null) failure = caught else if (prior !== caught) prior.addSuppressed(caught)
            }
        }
        attempt { closeWriter() }
        attempt { closeReader() }
        if (createAttempted && !unlinked) attempt {
            if (identity != null) {
                originalNamedEmpty(); io.unlink(file.path); unlinked = true
            } else {
                // An exclusive-create collision is never adopted or deleted.
                originalDirectory()
                try { io.stat(file.path); error("Unidentified stage path remains; cleanup retained") }
                catch (caught: ErrnoException) { if (caught.errno != OsConstants.ENOENT) throw caught }
                unlinked = true
            }
        }
        if (createAttempted && unlinked && !directorySynced) attempt {
            originalDirectory(); io.syncDirectory(journal.directory); directorySynced = true
        }
        failure?.let { throw it }
        check(writer == null && reader == null && (!createAttempted || unlinked && directorySynced))
        journal.disposed()
        retired = true
        return true
    }

    fun isDisposed() = retired
}
