package com.smallthingz.centeral.transfer

import android.system.ErrnoException
import android.system.OsConstants
import android.system.StructStat
import java.io.Closeable
import java.io.RandomAccessFile
import java.io.FileDescriptor
import java.io.FileInputStream
import java.io.FileOutputStream
import java.io.IOException
import java.nio.channels.ClosedChannelException
import java.nio.channels.FileChannel
import java.nio.file.AccessDeniedException
import java.nio.file.FileAlreadyExistsException
import java.nio.file.FileSystemLoopException
import java.nio.file.Files
import java.nio.file.LinkOption
import java.nio.file.NoSuchFileException
import java.nio.file.NotDirectoryException
import java.nio.file.Path
import java.nio.file.Paths
import java.nio.file.StandardCopyOption
import java.nio.file.StandardOpenOption
import java.nio.file.attribute.PosixFilePermissions
import java.nio.file.attribute.FileTime
import java.util.IdentityHashMap
import org.robolectric.annotation.Implementation
import org.robolectric.annotation.Implements
import org.robolectric.annotation.Resetter
import org.robolectric.shadows.ShadowLinux

/**
 * Host directory-I/O backend for these Robolectric tests, not an Android fd implementation.
 * A synthetic FileDescriptor identifies an owned real FileChannel. Public Java NIO cannot
 * fstat a FileChannel, so fstat returns the identity sampled around open. This tests the
 * product's identity comparisons but does not prove an atomic kernel open/fstat race bound.
 * Regular descriptors use real host streams and sampled path identity; substitution is rejected.
 * These checks model the exercised flags, not atomic kernel open/fstat or Android UID behavior.
 * O_WRONLY uses a read/write RandomAccessFile to expose a public host fd without truncation;
 * this fixture does not qualify denial of reads from a write-only descriptor.
 */
@Implements(className = "libcore.io.Linux", minSdk = 26, isInAndroidSdk = false)
open class DirectoryChannelShadowLinux : ShadowLinux() {
    @Implementation
    override fun lstat(path: String): StructStat = io("lstat") { unixStat(Paths.get(path)) }

    @Implementation
    override fun open(path: String, flags: Int, mode: Int): FileDescriptor {
        val target = Paths.get(path)
        val before = try { unixStat(target) } catch (_: NoSuchFileException) {
            return openRegular(target, flags, mode)
        } catch (failure: IOException) { throw errno("open", failure) }
        if (OsConstants.S_ISLNK(before.st_mode) && (flags and OsConstants.O_NOFOLLOW != 0 || Files.isDirectory(target))) {
            throw ErrnoException("open", OsConstants.ELOOP)
        }
        if (!OsConstants.S_ISDIR(before.st_mode)) return openRegular(target, flags, mode)
        if (!acceptsDirectoryFlags(flags)) {
            throw ErrnoException("open", OsConstants.EINVAL)
        }
        return io("open") {
            val channel = FileChannel.open(target, StandardOpenOption.READ, LinkOption.NOFOLLOW_LINKS)
            try {
                val after = unixStat(target)
                if (!OsConstants.S_ISDIR(after.st_mode) || before.st_dev != after.st_dev ||
                    before.st_ino != after.st_ino) {
                    throw IOException("Directory identity changed while opening the host channel")
                }
                val token = FileDescriptor()
                synchronized(handles) { handles[token] = Handle(channel, after, channel.isOpen) }
                token
            } catch (failure: Throwable) {
                try { channel.close() } catch (closeFailure: Throwable) { failure.addSuppressed(closeFailure) }
                throw failure
            }
        }
    }

    // The default fixture still rejects omitted product safety flags.
    protected open fun acceptsDirectoryFlags(flags: Int): Boolean =
        flags == (OsConstants.O_RDONLY or OsConstants.O_NOFOLLOW or
            OsConstants.O_NONBLOCK or PRIVATE_OPEN_CLOEXEC)

    @Implementation
    override fun fstat(descriptor: FileDescriptor): StructStat {
        val handle = synchronized(handles) { handles[descriptor] }
        if (handle == null) {
            if (!descriptor.valid()) throw ErrnoException("fstat", OsConstants.EBADF)
            val regular = synchronized(regularHandles) { regularHandles[descriptor] }
                ?: return super.fstat(descriptor) // External provider descriptors retain their separate host model.
            return io("fstat") {
                val current = unixStat(regular.path)
                if (!OsConstants.S_ISREG(current.st_mode) || current.st_dev != regular.identity.st_dev ||
                    current.st_ino != regular.identity.st_ino) throw IOException("Regular descriptor path identity changed")
                current
            }
        }
        synchronized(handle) {
            ensureOpen("fstat", handle)
            return handle.identity
        }
    }

    @Implementation
    protected fun fsync(descriptor: FileDescriptor) {
        val handle = synchronized(handles) { handles[descriptor] }
        if (handle == null) {
            // ShadowLinux has no fsync implementation. Use the real regular descriptor.
            if (!descriptor.valid()) throw ErrnoException("fsync", OsConstants.EBADF)
            io("fsync") { descriptor.sync() }
            return
        }
        synchronized(handle) {
            ensureOpen("fsync", handle)
            io("fsync") { handle.channel.force(true) }
        }
    }

    @Implementation
    protected fun close(descriptor: FileDescriptor) = closeOwnedDescriptor(descriptor)

    @Implementation
    protected fun rename(oldPath: String, newPath: String) {
        io("rename") {
            Files.move(Paths.get(oldPath), Paths.get(newPath),
                StandardCopyOption.ATOMIC_MOVE, StandardCopyOption.REPLACE_EXISTING)
        }
    }

    @Implementation
    protected fun link(oldPath: String, newPath: String) {
        io("link") {
            val original = Paths.get(oldPath)
            if (!Files.isRegularFile(original, LinkOption.NOFOLLOW_LINKS))
                throw ErrnoException("link", OsConstants.EINVAL)
            Files.createLink(Paths.get(newPath), original)
        }
    }

    @Implementation
    protected fun remove(path: String) {
        io("remove") {
            val target = Paths.get(path)
            if (!Files.isRegularFile(target, LinkOption.NOFOLLOW_LINKS))
                throw ErrnoException("remove", OsConstants.EINVAL)
            Files.delete(target)
        }
    }

    @Implementation
    protected fun getuid(): Int = hostUid

    private fun openRegular(path: Path, flags: Int, mode: Int): FileDescriptor = io("open") {
        val access = flags and OsConstants.O_ACCMODE
        val supported = OsConstants.O_ACCMODE or OsConstants.O_CREAT or OsConstants.O_EXCL or
            OsConstants.O_NOFOLLOW or OsConstants.O_NONBLOCK or OsConstants.O_APPEND or PRIVATE_OPEN_CLOEXEC
        val append = flags and OsConstants.O_APPEND != 0
        if (flags and supported.inv() != 0 || access !in listOf(OsConstants.O_RDONLY, OsConstants.O_WRONLY, OsConstants.O_RDWR) ||
            flags and OsConstants.O_EXCL != 0 && flags and OsConstants.O_CREAT == 0 ||
            append && (access != OsConstants.O_WRONLY || flags and OsConstants.O_CREAT != 0 ||
                flags and OsConstants.O_NOFOLLOW == 0)) {
            throw ErrnoException("open", OsConstants.EINVAL)
        }
        var before = try { unixStat(path) } catch (_: NoSuchFileException) { null }
        if (before != null && flags and OsConstants.O_CREAT != 0 && flags and OsConstants.O_EXCL != 0) {
            throw ErrnoException("open", OsConstants.EEXIST)
        }
        if (before == null) {
            if (flags and OsConstants.O_CREAT == 0) throw ErrnoException("open", OsConstants.ENOENT)
            if (mode != 0x180) throw ErrnoException("open", OsConstants.EINVAL)
            // CREATE_NEW is atomic; an intervening existing path is never opened or truncated.
            Files.createFile(path, PosixFilePermissions.asFileAttribute(PosixFilePermissions.fromString("rw-------")))
            before = unixStat(path)
        }
        if (OsConstants.S_ISLNK(before.st_mode)) throw ErrnoException("open", OsConstants.ELOOP)
        if (!OsConstants.S_ISREG(before.st_mode)) throw ErrnoException("open", OsConstants.EINVAL)
        val owner: Closeable
        val descriptor: FileDescriptor
        if (access == OsConstants.O_RDONLY) {
            val stream = FileInputStream(path.toFile()); owner = stream; descriptor = stream.fd
        } else if (append) {
            // Real host append descriptor, never seek/truncate the existing
            // file. Android kernel append still separately qualified.
            val stream = FileOutputStream(path.toFile(), true); owner = stream; descriptor = stream.fd
        } else {
            val file = RandomAccessFile(path.toFile(), "rw"); owner = file; descriptor = file.fd
        }
        try {
            val after = unixStat(path)
            if (!OsConstants.S_ISREG(after.st_mode) || before.st_dev != after.st_dev || before.st_ino != after.st_ino) {
                throw IOException("Regular file identity changed while opening")
            }
            synchronized(regularHandles) { regularHandles[descriptor] = RegularHandle(owner, path, after) }
            descriptor
        } catch (failure: Throwable) {
            try { owner.close() } catch (closeFailure: Throwable) { failure.addSuppressed(closeFailure) }
            throw failure
        }
    }

    companion object {
        private val hostUid: Int by lazy {
            Files.readAllLines(Paths.get("/proc/self/status")).single { it.startsWith("Uid:") }
                .trim().split(Regex("\\s+"))[1].toInt()
        }
        private data class RegularHandle(val owner: Closeable?, val path: Path, val identity: StructStat)
        private val regularHandles = IdentityHashMap<FileDescriptor, RegularHandle>()
        private data class Handle(val channel: FileChannel, val identity: StructStat,
                                  val observedOpen: Boolean, var closed: Boolean = false)
        private val handles = IdentityHashMap<FileDescriptor, Handle>()

        /** Sample identity for a fixture Provider's borrowed fd; its PFD owner keeps close responsibility. */
        internal fun trackProviderDescriptor(descriptor: FileDescriptor, path: Path) {
            check(descriptor.valid())
            val identity = unixStat(path)
            check(OsConstants.S_ISREG(identity.st_mode))
            synchronized(regularHandles) {
                check(!regularHandles.containsKey(descriptor)) { "Provider descriptor already tracked" }
                regularHandles[descriptor] = RegularHandle(null, path, identity)
            }
        }

        internal fun closeOwnedDescriptor(descriptor: FileDescriptor) {
            val handle = synchronized(handles) { handles[descriptor] }
            if (handle == null) {
                // Public Java closes the same real descriptor returned by baseline ShadowLinux.
                if (!descriptor.valid()) throw ErrnoException("close", OsConstants.EBADF)
                val regular = synchronized(regularHandles) { regularHandles[descriptor] }
                io("close") { if (regular?.owner != null) regular.owner.close() else FileInputStream(descriptor).close() }
                return
            }
            synchronized(handle) {
                if (handle.closed) throw ErrnoException("close", OsConstants.EBADF)
                // A failed close stays visible; it is never recorded as successful cleanup.
                io("close") { handle.channel.close() }
                handle.closed = true
            }
        }

        fun channelWasOpen(descriptor: FileDescriptor): Boolean = synchronized(handles) {
            handles[descriptor]?.observedOpen == true
        }
        fun channelIsOpen(descriptor: FileDescriptor): Boolean = synchronized(handles) {
            handles[descriptor]?.channel?.isOpen == true
        }
        fun closeWasRecorded(descriptor: FileDescriptor): Boolean = synchronized(handles) {
            handles[descriptor]?.closed == true
        }
        fun openChannelCount(): Int = synchronized(handles) { handles.values.count { it.channel.isOpen } } +
            synchronized(regularHandles) { regularHandles.keys.count { it.valid() } }

        /** Simulate loss of the actual owned channel; subsequent fsync/fstat must fail. */
        fun closeChannelForFailureTest(descriptor: FileDescriptor) {
            val handle = synchronized(handles) { checkNotNull(handles[descriptor]) }
            synchronized(handle) { handle.channel.close() }
        }

        @JvmStatic @Resetter
        fun reset() {
            // Sandbox cleanup is not evidence of normal product closure. Tests assert closure first.
            synchronized(handles) {
                var failure: Throwable? = null
                for (handle in handles.values) {
                    try { handle.channel.close() } catch (caught: Throwable) {
                        if (failure == null) failure = caught else failure.addSuppressed(caught)
                    }
                }
                handles.clear()
                synchronized(regularHandles) {
                    for (handle in regularHandles.values) {
                        try { handle.owner?.close() } catch (caught: Throwable) {
                            if (failure == null) failure = caught else failure.addSuppressed(caught)
                        }
                    }
                    regularHandles.clear()
                }
                failure?.let { throw it }
            }
        }

        private fun ensureOpen(operation: String, handle: Handle) {
            if (handle.closed || !handle.channel.isOpen) throw ErrnoException(operation, OsConstants.EBADF)
        }
        private fun unixStat(path: Path): StructStat {
            val values = Files.readAttributes(path, "unix:*", LinkOption.NOFOLLOW_LINKS)
            fun number(key: String) = (values.getValue(key) as Number).toLong()
            fun seconds(key: String) = (values.getValue(key) as FileTime).toMillis() / 1000L
            return StructStat(number("dev"), number("ino"), number("mode").toInt(), number("nlink"),
                number("uid").toInt(), number("gid").toInt(), number("rdev"), number("size"),
                seconds("lastAccessTime"), seconds("lastModifiedTime"), seconds("ctime"), 0L, 0L)
        }
        private inline fun <T> io(operation: String, block: () -> T): T = try { block() }
            catch (failure: IOException) { throw errno(operation, failure) }
        private fun errno(operation: String, failure: IOException): ErrnoException {
            val code = when (failure) {
                is NoSuchFileException -> OsConstants.ENOENT
                is AccessDeniedException -> OsConstants.EACCES
                is FileAlreadyExistsException -> OsConstants.EEXIST
                is NotDirectoryException -> OsConstants.ENOTDIR
                is FileSystemLoopException -> OsConstants.ELOOP
                is ClosedChannelException -> OsConstants.EBADF
                else -> OsConstants.EIO
            }
            return ErrnoException(operation, code, failure)
        }
    }
}

/** The installed Robolectric BlockGuardOs.close is a no-op; route it to the same owned handles. */
@Implements(className = "libcore.io.BlockGuardOs", minSdk = 26, isInAndroidSdk = false)
class DirectoryChannelShadowBlockGuardOs {
    @Implementation
    protected fun close(descriptor: FileDescriptor) = DirectoryChannelShadowLinux.closeOwnedDescriptor(descriptor)
}
