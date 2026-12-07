package com.smallthingz.centeral.livefolder

import android.os.ParcelFileDescriptor
import android.system.ErrnoException
import android.system.OsConstants
import java.io.File
import java.io.FileDescriptor
import java.io.FileInputStream
import java.io.IOException
import java.util.IdentityHashMap
import org.robolectric.annotation.Implementation
import org.robolectric.annotation.Implements
import org.robolectric.annotation.RealObject
import org.robolectric.annotation.Resetter
import org.robolectric.shadows.ShadowLinux
import org.robolectric.shadows.ShadowParcelFileDescriptor

/** Test-only bridge for exact Provider-owned descriptors. Reads and seeks use the actual host
 * descriptor/channel, while the PFD remains its close owner. Default Robolectric has no Os.read
 * or lseek implementation and its reliable pipe is a regular-file pair. Nonseekability and the
 * reliable error receipt are explicitly modeled here, not claimed as Android kernel-pipe proof.
 * An error receipt is exposed only by checkError after an actual read has observed host EOF.
 * Unknown/closed descriptors fail; this bridge never supplies expected payload bytes or hashes. */
internal object OwnedSafDescriptorIo {
    private class Entry(val input: FileInputStream, val seekable: Boolean, val errorAtEof: String?) {
        var eofObserved = false
    }
    private val entries = IdentityHashMap<FileDescriptor, Entry>()

    fun open(file: File, seekable: Boolean = true, errorAtEof: String? = null): ParcelFileDescriptor {
        val descriptor = ParcelFileDescriptor.open(file, ParcelFileDescriptor.MODE_READ_ONLY)
        try {
            val fd = descriptor.fileDescriptor
            check(fd.valid())
            val entry = Entry(FileInputStream(fd), seekable, errorAtEof)
            synchronized(entries) { check(entries.put(fd, entry) == null) }
            return descriptor
        } catch (failure: Throwable) {
            try { descriptor.close() } catch (cleanup: Throwable) { failure.addSuppressed(cleanup) }
            throw failure
        }
    }

    private fun entry(fd: FileDescriptor, operation: String): Entry = synchronized(entries) {
        if (!fd.valid()) throw ErrnoException(operation, OsConstants.EBADF)
        entries[fd] ?: throw ErrnoException(operation, OsConstants.EBADF)
    }

    fun seek(fd: FileDescriptor, offset: Long, whence: Int): Long {
        val entry = entry(fd, "lseek")
        synchronized(entry) {
            if (!entry.seekable) throw ErrnoException("lseek", OsConstants.ESPIPE)
            if (whence != OsConstants.SEEK_SET || offset < 0) throw ErrnoException("lseek", OsConstants.EINVAL)
            try {
                entry.input.channel.position(offset)
                entry.eofObserved = false
                return entry.input.channel.position()
            } catch (failure: IOException) { throw ErrnoException("lseek", OsConstants.EIO, failure) }
        }
    }

    fun read(fd: FileDescriptor, bytes: ByteArray, offset: Int, count: Int): Int {
        val entry = entry(fd, "read")
        require(offset >= 0 && count >= 0 && offset <= bytes.size - count)
        synchronized(entry) {
            try {
                val actual = entry.input.read(bytes, offset, count)
                if (actual < 0) { entry.eofObserved = true;return 0 }
                return actual
            } catch (failure: IOException) { throw ErrnoException("read", OsConstants.EIO, failure) }
        }
    }

    fun isNonSeekable(descriptor: ParcelFileDescriptor): Boolean =
        !entry(descriptor.fileDescriptor, "statSize").seekable

    fun checkError(descriptor: ParcelFileDescriptor) {
        val entry = entry(descriptor.fileDescriptor, "checkError")
        synchronized(entry) {
            check(entry.eofObserved) { "Reliable status checked before an actual EOF observation" }
            entry.errorAtEof?.let { throw IOException(it) }
        }
    }

    fun resetAfterOwnersClose() {
        synchronized(entries) {
            // Reset is not substitute cleanup: a leaked original PFD remains a test failure.
            check(entries.keys.none { it.valid() }) { "Provider descriptor owner has not closed" }
            entries.clear()
        }
    }
}

@Implements(className = "libcore.io.Linux", minSdk = 26, isInAndroidSdk = false)
class OwnedSafDescriptorShadowLinux : ShadowLinux() {
    @Implementation
    protected fun lseek(fd: FileDescriptor, offset: Long, whence: Int): Long =
        OwnedSafDescriptorIo.seek(fd, offset, whence)

    @Implementation
    protected fun read(fd: FileDescriptor, bytes: ByteArray, offset: Int, count: Int): Int =
        OwnedSafDescriptorIo.read(fd, bytes, offset, count)

    companion object {
        @JvmStatic @Resetter fun resetOwnedDescriptors() = OwnedSafDescriptorIo.resetAfterOwnersClose()
    }
}

@Implements(ParcelFileDescriptor::class)
open class OwnedSafDescriptorShadowPfd : ShadowParcelFileDescriptor() {
    @RealObject private lateinit var descriptor: ParcelFileDescriptor

    // A modeled pipe has no known descriptor size. Exposing its regular backing-file
    // length would reject at Open before the intended actual read/EOF consistency check.
    // Seekable descriptors retain the inherited real size; unknown/closed owners reject.
    @Implementation
    protected override fun getStatSize(): Long =
        if (OwnedSafDescriptorIo.isNonSeekable(descriptor)) -1L else super.getStatSize()

    @Implementation
    protected fun checkError() = OwnedSafDescriptorIo.checkError(descriptor)
}

// ContentResolver creates this PFD subclass around the provider's original descriptor.
// Robolectric 4.15.1 invalidates shadow creators by the explicitly mapped class name;
// changing only the superclass leaves a previously used wrapper's default creator cached.
// Map the wrapper too, preserving the inherited real PFD wrapping and close behavior.
@Implements(className = "android.content.ContentResolver\$ParcelFileDescriptorInner", isInAndroidSdk = false)
class OwnedSafDescriptorShadowResolverPfd : OwnedSafDescriptorShadowPfd()
