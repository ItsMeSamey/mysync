package com.smallthingz.centeral.transfer

import android.app.Application
import android.system.ErrnoException
import android.system.Os
import android.system.OsConstants
import com.smallthingz.centeral.managedsync.ManagedStoreDirectoryShadowLinux
import java.io.File
import java.io.FileOutputStream
import java.nio.file.Files
import java.nio.file.LinkOption
import org.junit.Assert.*
import org.junit.FixMethodOrder
import org.junit.Test
import org.junit.runner.RunWith
import org.junit.runners.MethodSorters
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import org.robolectric.shadow.api.Shadow
import org.robolectric.shadows.ShadowBlockGuardOs
import org.robolectric.shadows.ShadowLinux
import org.robolectric.util.ReflectionHelpers

/** Run the whole class to exercise shadow-map transitions in one cached SDK 35 sandbox. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], manifest = Config.NONE, application = LibcoreShadowLifecycleTest.ProbeApplication::class)
@FixMethodOrder(MethodSorters.NAME_ASCENDING)
class LibcoreShadowLifecycleTest {
    @Test fun a_baselineStartsWithItsOwnOsInstances() {
        assertCurrentOs(0, ShadowLinux::class.java, ShadowBlockGuardOs::class.java)
        exerciseBaselineFile()
    }

    @Test
    @Config(shadows = [DirectoryChannelShadowLinux::class, DirectoryChannelShadowBlockGuardOs::class])
    fun b_directoryShadowReplacesBaselineBeforeApplicationStartup() {
        assertCurrentOs(1, DirectoryChannelShadowLinux::class.java, DirectoryChannelShadowBlockGuardOs::class.java)
        exerciseDirectoryIo(safeDirectoryFlags, OsConstants.O_RDONLY)
    }

    @Test
    @Config(shadows = [ManagedStoreDirectoryShadowLinux::class, DirectoryChannelShadowBlockGuardOs::class])
    fun c_managedShadowReplacesDirectoryShadowAndUsesItsOwnFlags() {
        assertCurrentOs(2, ManagedStoreDirectoryShadowLinux::class.java, DirectoryChannelShadowBlockGuardOs::class.java)
        exerciseDirectoryIo(OsConstants.O_RDONLY, safeDirectoryFlags)
    }

    @Test fun d_baselineReturnsWithFreshOsInstances() {
        try {
            assertCurrentOs(3, ShadowLinux::class.java, ShadowBlockGuardOs::class.java)
            exerciseBaselineFile()
        } finally {
            previousRaw = null
            previousGuarded = null
            nextStep = 0
        }
    }

    /** Capture the installed shadows during application startup, before any test body. */
    class ProbeApplication : Application() {
        lateinit var rawOs: Any
        lateinit var guardedOs: Any
        lateinit var linuxShadow: Any
        lateinit var guardShadow: Any

        override fun onCreate() {
            super.onCreate()
            val libcore = Class.forName("libcore.io.Libcore", true, javaClass.classLoader)
            rawOs = ReflectionHelpers.getStaticField(libcore, "rawOs")
            guardedOs = ReflectionHelpers.getStaticField(libcore, "os")
            linuxShadow = Shadow.extract(rawOs)
            guardShadow = Shadow.extract(guardedOs)
        }
    }

    private fun assertCurrentOs(step: Int, linuxShadowClass: Class<*>, guardShadowClass: Class<*>) {
        assertEquals("Run all four transitions in their declared order and the same sandbox", step, nextStep)
        val app = RuntimeEnvironment.getApplication() as ProbeApplication
        val libcore = Class.forName("libcore.io.Libcore", true, javaClass.classLoader)
        assertSame(javaClass.classLoader, libcore.classLoader)
        assertSame(app.rawOs, ReflectionHelpers.getStaticField<Any>(libcore, "rawOs"))
        assertSame(app.guardedOs, ReflectionHelpers.getStaticField<Any>(libcore, "os"))
        assertSame("BlockGuardOs must delegate to the current Linux instance",
            app.rawOs, ReflectionHelpers.getField<Any>(app.guardedOs, "os"))
        assertSame(linuxShadowClass, app.linuxShadow.javaClass)
        assertSame(guardShadowClass, app.guardShadow.javaClass)
        previousRaw?.let {
            assertSame("The transition must reuse the Android classloader", it.javaClass, app.rawOs.javaClass)
            assertNotSame("Linux must be recreated for the new shadow map", it, app.rawOs)
            assertNotSame("BlockGuardOs must be recreated with its new delegate", previousGuarded, app.guardedOs)
        }
        previousRaw = app.rawOs
        previousGuarded = app.guardedOs
        nextStep++
    }

    private fun exerciseBaselineFile() = withDirectory { root ->
        val file = File(root, "baseline")
        val descriptor = Os.open(file.path, OsConstants.O_RDWR or OsConstants.O_CREAT, 0x180)
        FileOutputStream(descriptor).use { output ->
            output.write(byteArrayOf(3, 1, 4))
            output.fd.sync()
        }
        assertFalse(descriptor.valid())
        assertArrayEquals(byteArrayOf(3, 1, 4), file.readBytes())
    }

    private fun exerciseDirectoryIo(flags: Int, rejectedFlags: Int) = withDirectory { root ->
        assertEquals(0, DirectoryChannelShadowLinux.openChannelCount())
        val expected = Files.readAttributes(root.toPath(), "unix:dev,ino", LinkOption.NOFOLLOW_LINKS)
        val descriptor = Os.open(root.path, flags, 0)
        try {
            assertTrue(DirectoryChannelShadowLinux.channelIsOpen(descriptor))
            val identity = Os.fstat(descriptor)
            assertEquals((expected.getValue("dev") as Number).toLong(), identity.st_dev)
            assertEquals((expected.getValue("ino") as Number).toLong(), identity.st_ino)
            Os.fsync(descriptor)
        } finally {
            Os.close(descriptor)
        }
        assertTrue(DirectoryChannelShadowLinux.closeWasRecorded(descriptor))
        assertFalse(DirectoryChannelShadowLinux.channelIsOpen(descriptor))

        val failed = Os.open(root.path, flags, 0)
        try {
            assertTrue(DirectoryChannelShadowLinux.channelIsOpen(failed))
            DirectoryChannelShadowLinux.closeChannelForFailureTest(failed)
            assertFalse(DirectoryChannelShadowLinux.channelIsOpen(failed))
            val error = assertThrows(ErrnoException::class.java) { Os.fsync(failed) }
            assertEquals(OsConstants.EBADF, error.errno)
            assertFalse(DirectoryChannelShadowLinux.closeWasRecorded(failed))
        } finally {
            Os.close(failed)
        }
        assertTrue(DirectoryChannelShadowLinux.channelWasOpen(failed))
        assertTrue(DirectoryChannelShadowLinux.closeWasRecorded(failed))
        assertEquals(0, DirectoryChannelShadowLinux.openChannelCount())
        assertEquals(OsConstants.EBADF, assertThrows(ErrnoException::class.java) { Os.close(failed) }.errno)
        val rejected = assertThrows(ErrnoException::class.java) {
            val unexpected = Os.open(root.path, rejectedFlags, 0)
            try {
                fail("The selected shadow accepted another fixture's directory flags")
            } finally {
                Os.close(unexpected)
            }
        }
        assertEquals(OsConstants.EINVAL, rejected.errno)
    }

    private fun withDirectory(block: (File) -> Unit) {
        val root = Files.createTempDirectory("centeral-libcore-lifecycle-").toFile().canonicalFile
        try {
            block(root)
        } finally {
            Files.walk(root.toPath()).use { paths ->
                paths.sorted(Comparator.reverseOrder()).forEach { Files.deleteIfExists(it) }
            }
        }
    }

    companion object {
        // Retained references make a new sandbox or a reused OS object fail the regression.
        private var nextStep = 0
        private var previousRaw: Any? = null
        private var previousGuarded: Any? = null
        private val safeDirectoryFlags get() = OsConstants.O_RDONLY or OsConstants.O_NOFOLLOW or
            OsConstants.O_NONBLOCK or PRIVATE_OPEN_CLOEXEC
    }
}
