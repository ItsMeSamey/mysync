package com.smallthingz.centeral.transfer

import android.system.Os
import android.system.OsConstants
import java.io.File
import java.io.FileDescriptor

// Android NDK asm-generic/fcntl.h defines O_CLOEXEC as 02000000 for all four
// supported ABIs. Older public Android SDKs do not expose OsConstants.O_CLOEXEC.
internal const val PRIVATE_OPEN_CLOEXEC = 0x80000

/** Sync app-private directory metadata, rejecting a substituted path or descriptor. */
internal fun syncPrivateDirectory(
    directory: File,
    open: (String, Int, Int) -> FileDescriptor = Os::open,
    sync: (FileDescriptor) -> Unit = Os::fsync,
) {
    val before = Os.lstat(directory.path)
    check(OsConstants.S_ISDIR(before.st_mode) && directory.canonicalFile == directory.absoluteFile) {
        "Transfer journal directory is not a direct directory"
    }
    // NONBLOCK prevents a raced-in FIFO from blocking before fstat rejects its type.
    val descriptor = open(directory.path,
        OsConstants.O_RDONLY or OsConstants.O_NOFOLLOW or OsConstants.O_NONBLOCK or PRIVATE_OPEN_CLOEXEC, 0)
    var failure: Throwable? = null
    try {
        val opened = Os.fstat(descriptor)
        check(OsConstants.S_ISDIR(opened.st_mode) && opened.st_dev == before.st_dev && opened.st_ino == before.st_ino) {
            "Transfer journal directory changed before synchronization"
        }
        sync(descriptor)
        val after = Os.lstat(directory.path)
        check(OsConstants.S_ISDIR(after.st_mode) && after.st_dev == opened.st_dev && after.st_ino == opened.st_ino &&
            directory.canonicalFile == directory.absoluteFile) {
            "Transfer journal directory changed during synchronization; durability is unconfirmed"
        }
    } catch (caught: Throwable) {
        failure = caught
        throw caught
    } finally {
        try { Os.close(descriptor) } catch (closeFailure: Throwable) {
            if (failure == null) throw closeFailure
            failure.addSuppressed(closeFailure)
        }
    }
}
