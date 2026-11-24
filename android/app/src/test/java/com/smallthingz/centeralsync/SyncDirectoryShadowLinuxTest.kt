package com.smallthingz.centeralsync

import android.system.ErrnoException
import android.system.Os
import android.system.OsConstants
import java.io.File
import java.io.FileDescriptor
import java.nio.file.Files
import java.nio.file.LinkOption
import org.junit.After
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], shadows = [SyncDirectoryShadowLinux::class, SyncDirectoryShadowBlockGuardOs::class])
class SyncDirectoryShadowLinuxTest {
    @After fun noRealDirectoryChannelRemainsOpen() {
        assertEquals(0, SyncDirectoryShadowLinux.openChannelCount())
    }

    private fun withDirectory(block: (File) -> Unit) {
        val root = Files.createTempDirectory("centeralsync-shadow-directory-").toFile().canonicalFile
        try { block(root) } finally {
            Files.walk(root.toPath()).use { paths ->
                paths.sorted(java.util.Comparator.reverseOrder()).forEach { Files.deleteIfExists(it) }
            }
        }
    }
    private val flags get() = OsConstants.O_RDONLY

    @Test fun realChannelSyncAndClosureKeepModeledTokenIdentity() = withDirectory { root ->
        val invalid = assertThrows(ErrnoException::class.java) { Os.fstat(FileDescriptor()) }
        assertEquals(OsConstants.EBADF, invalid.errno)
        val expected = Files.readAttributes(root.toPath(), "unix:dev,ino,mode", LinkOption.NOFOLLOW_LINKS)
        val descriptor = Os.open(root.path, flags, 0)
        try {
            assertTrue(SyncDirectoryShadowLinux.channelIsOpen(descriptor))
            val opened = Os.fstat(descriptor)
            assertEquals((expected.getValue("dev") as Number).toLong(), opened.st_dev)
            assertEquals((expected.getValue("ino") as Number).toLong(), opened.st_ino)
            assertEquals((expected.getValue("mode") as Number).toInt(), opened.st_mode)
            Os.fsync(descriptor)
        } finally { Os.close(descriptor) }
        assertTrue(SyncDirectoryShadowLinux.channelWasOpen(descriptor))
        assertFalse(SyncDirectoryShadowLinux.channelIsOpen(descriptor))
        assertTrue(SyncDirectoryShadowLinux.closeWasRecorded(descriptor))
        for (operation in listOf<() -> Unit>({ Os.fstat(descriptor) },
            { Os.fsync(descriptor) }, { Os.close(descriptor) })) {
            assertEquals(OsConstants.EBADF, assertThrows(ErrnoException::class.java) { operation() }.errno)
        }
    }

    @Test fun lstatDoesNotFollowLinkAndDirectoryOpenRejectsLink() = withDirectory { root ->
        val target = File(root, "target").apply { mkdir() }
        val link = File(root, "link")
        Files.createSymbolicLink(link.toPath(), target.toPath())
        assertTrue(OsConstants.S_ISLNK(Os.lstat(link.path).st_mode))
        assertTrue(OsConstants.S_ISDIR(Os.lstat(target.path).st_mode))
        val failure = assertThrows(ErrnoException::class.java) { Os.open(link.path, flags, 0) }
        assertEquals(OsConstants.ELOOP, failure.errno)
        assertEquals(0, SyncDirectoryShadowLinux.openChannelCount())
    }

    @Test fun actualChannelLossDoesNotBecomeSuccessfulFsync() = withDirectory { root ->
        val descriptor = Os.open(root.path, flags, 0)
        try {
            assertTrue(SyncDirectoryShadowLinux.channelIsOpen(descriptor))
            SyncDirectoryShadowLinux.closeChannelForFailureTest(descriptor)
            assertFalse(SyncDirectoryShadowLinux.channelIsOpen(descriptor))
            val failure = assertThrows(ErrnoException::class.java) { Os.fsync(descriptor) }
            assertEquals(OsConstants.EBADF, failure.errno)
            assertFalse(SyncDirectoryShadowLinux.closeWasRecorded(descriptor))
        } finally { Os.close(descriptor) }
        assertTrue(SyncDirectoryShadowLinux.closeWasRecorded(descriptor))
    }

    @Test fun directoryFlagsMustExactlyMatchTheProductContract() = withDirectory { root ->
        for (unsupported in listOf(flags or OsConstants.O_WRONLY,
            flags or OsConstants.O_NOFOLLOW)) {
            val failure = assertThrows(ErrnoException::class.java) {
                Os.open(root.path, unsupported, 0)
            }
            assertEquals(OsConstants.EINVAL, failure.errno)
        }
        assertEquals(0, SyncDirectoryShadowLinux.openChannelCount())
    }

}
