package com.smallthingz.centeral.transfer

import android.system.ErrnoException
import android.system.Os
import android.system.OsConstants
import java.io.File
import java.io.FileDescriptor
import java.io.FileInputStream
import java.io.FileOutputStream
import java.nio.file.Files
import java.nio.file.LinkOption
import org.junit.After
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [28, 35], shadows = [DirectoryChannelShadowLinux::class, DirectoryChannelShadowBlockGuardOs::class])
class DirectoryChannelShadowLinuxTest {
    @After fun noRealDirectoryChannelRemainsOpen() {
        assertEquals(0, DirectoryChannelShadowLinux.openChannelCount())
    }

    private fun withDirectory(block: (File) -> Unit) {
        val root = Files.createTempDirectory("centeral-shadow-directory-").toFile().canonicalFile
        try { block(root) } finally {
            Files.walk(root.toPath()).use { paths ->
                paths.sorted(java.util.Comparator.reverseOrder()).forEach { Files.deleteIfExists(it) }
            }
        }
    }
    private val flags get() = OsConstants.O_RDONLY or OsConstants.O_NOFOLLOW or
        OsConstants.O_NONBLOCK or PRIVATE_OPEN_CLOEXEC

    @Test fun realChannelSyncAndClosureKeepModeledTokenIdentity() = withDirectory { root ->
        val invalid = assertThrows(ErrnoException::class.java) { Os.fstat(FileDescriptor()) }
        assertEquals(OsConstants.EBADF, invalid.errno)
        val expected = Files.readAttributes(root.toPath(), "unix:dev,ino,mode", LinkOption.NOFOLLOW_LINKS)
        val descriptor = Os.open(root.path, flags, 0)
        try {
            assertTrue(DirectoryChannelShadowLinux.channelIsOpen(descriptor))
            val opened = Os.fstat(descriptor)
            assertEquals((expected.getValue("dev") as Number).toLong(), opened.st_dev)
            assertEquals((expected.getValue("ino") as Number).toLong(), opened.st_ino)
            assertEquals((expected.getValue("mode") as Number).toInt(), opened.st_mode)
            Os.fsync(descriptor)
        } finally { Os.close(descriptor) }
        assertTrue(DirectoryChannelShadowLinux.channelWasOpen(descriptor))
        assertFalse(DirectoryChannelShadowLinux.channelIsOpen(descriptor))
        assertTrue(DirectoryChannelShadowLinux.closeWasRecorded(descriptor))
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
        assertEquals(0, DirectoryChannelShadowLinux.openChannelCount())
    }

    @Test fun actualChannelLossDoesNotBecomeSuccessfulFsync() = withDirectory { root ->
        val descriptor = Os.open(root.path, flags, 0)
        try {
            assertTrue(DirectoryChannelShadowLinux.channelIsOpen(descriptor))
            DirectoryChannelShadowLinux.closeChannelForFailureTest(descriptor)
            assertFalse(DirectoryChannelShadowLinux.channelIsOpen(descriptor))
            val failure = assertThrows(ErrnoException::class.java) { Os.fsync(descriptor) }
            assertEquals(OsConstants.EBADF, failure.errno)
            assertFalse(DirectoryChannelShadowLinux.closeWasRecorded(descriptor))
        } finally { Os.close(descriptor) }
        assertTrue(DirectoryChannelShadowLinux.closeWasRecorded(descriptor))
    }

    @Test fun directoryFlagsMustExactlyMatchTheProductContract() = withDirectory { root ->
        for (unsupported in listOf(flags or OsConstants.O_WRONLY,
            flags and OsConstants.O_NOFOLLOW.inv())) {
            val failure = assertThrows(ErrnoException::class.java) {
                Os.open(root.path, unsupported, 0)
            }
            assertEquals(OsConstants.EINVAL, failure.errno)
        }
        assertEquals(0, DirectoryChannelShadowLinux.openChannelCount())
    }

    @Test fun baselineRegularDescriptorUsesRealSyncAndCloseBridge() = withDirectory { root ->
        val target = File(root, "regular")
        // Real host descriptor I/O; no claim of atomic Android kernel open/fstat races.
        val descriptor = Os.open(target.path, OsConstants.O_WRONLY or OsConstants.O_CREAT, 384)
        val output = FileOutputStream(descriptor)
        try {
            output.write(byteArrayOf(7, 3, 9))
            output.flush()
            Os.fsync(descriptor)
            assertTrue(descriptor.valid())
            Os.close(descriptor)
            assertFalse(descriptor.valid())
        } finally { output.close() }
        assertArrayEquals(byteArrayOf(7, 3, 9), target.readBytes())
        val committed = File(root, "committed").apply { writeText("old snapshot") }
        Os.rename(target.path, committed.path)
        assertFalse(target.exists())
        assertArrayEquals(byteArrayOf(7, 3, 9), committed.readBytes())
        val missing = assertThrows(ErrnoException::class.java) { Os.rename(target.path, committed.path) }
        assertEquals(OsConstants.ENOENT, missing.errno)
        assertArrayEquals(byteArrayOf(7, 3, 9), committed.readBytes())
    }
    @Test fun exactLegacyAppendAndNonReplacingHardlinkUseRealHostFiles() = withDirectory { root ->
        val target = File(root, "legacy-stage").apply { writeBytes(byteArrayOf(1, 2, 3)) }
        val append = OsConstants.O_WRONLY or OsConstants.O_APPEND or OsConstants.O_NOFOLLOW
        FileOutputStream(Os.open(target.path, append, 0)).use {
            it.write(byteArrayOf(4, 5)); it.fd.sync()
        }
        assertArrayEquals(byteArrayOf(1, 2, 3, 4, 5), target.readBytes())
        val symlink = File(root, "legacy-symlink")
        Files.createSymbolicLink(symlink.toPath(), target.toPath())
        assertEquals(OsConstants.ELOOP, assertThrows(ErrnoException::class.java) {
            Os.open(symlink.path, append, 0)
        }.errno)
        val published = File(root, "legacy-published")
        Os.link(target.path, published.path)
        assertEquals(Os.lstat(target.path).st_ino, Os.lstat(published.path).st_ino)
        assertEquals(OsConstants.EEXIST, assertThrows(ErrnoException::class.java) {
            Os.link(target.path, published.path)
        }.errno)
        Os.remove(target.path)
        assertFalse(target.exists())
        assertArrayEquals(byteArrayOf(1, 2, 3, 4, 5), published.readBytes())
    }

    @Test fun regularReadCreateAndIdentityUseOwnedHostDescriptors() = withDirectory { root ->
        val target = File(root, "private-record")
        val missing = assertThrows(ErrnoException::class.java) { Os.open(target.path, flags, 0) }
        assertEquals(OsConstants.ENOENT, missing.errno)
        assertFalse(target.exists())
        val create = OsConstants.O_WRONLY or OsConstants.O_CREAT or OsConstants.O_EXCL or
            OsConstants.O_NOFOLLOW or PRIVATE_OPEN_CLOEXEC
        val descriptor = Os.open(target.path, create, 0x180)
        FileOutputStream(descriptor).use { stream ->
            stream.write(byteArrayOf(4, 8, 15)); stream.fd.sync()
            val actual = Os.fstat(descriptor)
            assertEquals(3L, actual.st_size)
            assertEquals(0x180, actual.st_mode and 0xfff)
            assertEquals(Os.getuid(), actual.st_uid)
            assertEquals(1L, actual.st_nlink)
        }
        assertFalse(descriptor.valid())
        assertEquals(OsConstants.EEXIST,
            assertThrows(ErrnoException::class.java) { Os.open(target.path, create, 0x180) }.errno)
        assertArrayEquals(byteArrayOf(4, 8, 15), target.readBytes())
        val read = Os.open(target.path, flags, 0)
        FileInputStream(read).use { stream ->
            assertArrayEquals(byteArrayOf(4, 8, 15), stream.readBytes())
            assertEquals(3L, Os.fstat(read).st_size)
            val displaced = File(root, "original-record")
            Files.move(target.toPath(), displaced.toPath())
            target.writeText("replacement")
            assertEquals(OsConstants.EIO,
                assertThrows(ErrnoException::class.java) { Os.fstat(read) }.errno)
        }
        val link = File(root, "link")
        Files.createSymbolicLink(link.toPath(), target.toPath())
        assertEquals(OsConstants.ELOOP,
            assertThrows(ErrnoException::class.java) { Os.open(link.path, flags, 0) }.errno)
        assertEquals("replacement", target.readText())
    }

}
