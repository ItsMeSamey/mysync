package com.smallthingz.centeral.transfer

import android.system.ErrnoException
import android.system.Os
import android.system.OsConstants
import java.io.File
import java.io.FileDescriptor
import java.nio.file.Files
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [28, 35], shadows = [DirectoryChannelShadowLinux::class, DirectoryChannelShadowBlockGuardOs::class])
class PrivateDirectorySyncTest {
    private fun withDirectory(block: (File) -> Unit) {
        val root = Files.createTempDirectory("centeral-directory-sync-").toFile().canonicalFile
        try { block(root) } finally {
            Files.walk(root.toPath()).use { paths ->
                paths.sorted(java.util.Comparator.reverseOrder()).forEach { Files.deleteIfExists(it) }
            }
        }
    }

    private fun assertClosed(descriptor: FileDescriptor) {
        assertTrue(DirectoryChannelShadowLinux.channelWasOpen(descriptor))
        assertFalse(DirectoryChannelShadowLinux.channelIsOpen(descriptor))
        assertTrue(DirectoryChannelShadowLinux.closeWasRecorded(descriptor))
        assertFalse(descriptor.valid())
        val failure = assertThrows(ErrnoException::class.java) { Os.fstat(descriptor) }
        assertEquals(OsConstants.EBADF, failure.errno)
    }

    @Test fun directorySyncUsesRealChannelAndClosesItsModeledDescriptor() = withDirectory { root ->
        var descriptor: FileDescriptor? = null
        syncPrivateDirectory(root, sync = {
            descriptor = it
            assertTrue(DirectoryChannelShadowLinux.channelIsOpen(it))
            Os.fsync(it)
        })
        assertClosed(checkNotNull(descriptor))
    }

    @Test fun regularFileAndSymlinkAreRejectedBeforeOpen() = withDirectory { root ->
        val file = File(root, "regular").apply { writeText("kept") }
        val link = File(root, "alias")
        Files.createSymbolicLink(link.toPath(), root.toPath())
        for (candidate in listOf(file, link)) {
            var opened = false
            assertThrows(IllegalStateException::class.java) {
                syncPrivateDirectory(candidate, open = { path, flags, mode ->
                    opened = true; Os.open(path, flags, mode)
                })
            }
            assertFalse(opened)
        }
        assertEquals("kept", file.readText())
    }

    @Test fun replacementBeforeOpenIsRejectedAndOpenedDescriptorCloses() = withDirectory { root ->
        val directory = File(root, "journal").apply { mkdir() }
        val retained = File(root, "retained")
        var descriptor: FileDescriptor? = null
        var synced = false
        assertThrows(IllegalStateException::class.java) {
            syncPrivateDirectory(directory, open = { path, flags, mode ->
                check(directory.renameTo(retained)); check(directory.mkdir())
                Os.open(path, flags, mode).also { descriptor = it }
            }, sync = { synced = true; Os.fsync(it) })
        }
        assertFalse(synced)
        assertTrue(retained.isDirectory)
        assertTrue(directory.isDirectory)
        assertClosed(checkNotNull(descriptor))
    }

    @Test fun fsyncFailurePropagatesAndDescriptorCloses() = withDirectory { root ->
        val expected = ErrnoException("fsync", OsConstants.EIO)
        var descriptor: FileDescriptor? = null
        val actual = assertThrows(ErrnoException::class.java) {
            syncPrivateDirectory(root, sync = { descriptor = it; throw expected })
        }
        assertSame(expected, actual)
        assertClosed(checkNotNull(descriptor))
    }

    @Test fun replacementAfterFsyncReportsUnconfirmedDurabilityAndCloses() = withDirectory { root ->
        val directory = File(root, "journal").apply { mkdir() }
        val retained = File(root, "retained")
        var descriptor: FileDescriptor? = null
        val failure = assertThrows(IllegalStateException::class.java) {
            syncPrivateDirectory(directory, sync = {
                descriptor = it
                Os.fsync(it)
                check(directory.renameTo(retained)); check(directory.mkdir())
            })
        }
        assertTrue(failure.message!!.contains("durability is unconfirmed"))
        assertTrue(retained.isDirectory)
        assertTrue(directory.isDirectory)
        assertClosed(checkNotNull(descriptor))
    }
}
