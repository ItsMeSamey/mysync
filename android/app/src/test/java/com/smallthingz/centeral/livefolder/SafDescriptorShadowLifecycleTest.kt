package com.smallthingz.centeral.livefolder

import android.app.Application
import android.content.ContentProvider
import android.content.ContentValues
import android.content.pm.ProviderInfo
import android.database.Cursor
import android.net.Uri
import android.os.ParcelFileDescriptor
import android.system.Os
import android.system.OsConstants
import java.io.File
import org.junit.Assert.*
import org.junit.FixMethodOrder
import org.junit.Test
import org.junit.runner.RunWith
import org.junit.runners.MethodSorters
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import org.robolectric.shadow.api.Shadow
import org.robolectric.shadows.ShadowContentResolver
import org.robolectric.shadows.ShadowParcelFileDescriptor

/** Run the whole class: a fresh sandbox would hide the resolver subclass's cached shadow creator. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, manifest = Config.NONE)
@FixMethodOrder(MethodSorters.NAME_ASCENDING)
class SafDescriptorShadowLifecycleTest {
    @Test fun a_defaultResolverUsesDefaultPfdShadow() = exercise(0, owned = false)

    @Test
    @Config(shadows = [OwnedSafDescriptorShadowLinux::class, OwnedSafDescriptorShadowPfd::class,
        OwnedSafDescriptorShadowResolverPfd::class])
    fun b_ownedResolverReplacesDefaultPfdShadow() = exercise(1, owned = true)

    @Test fun c_defaultResolverReplacesOwnedPfdShadow() = exercise(2, owned = false)

    @Test
    @Config(shadows = [OwnedSafDescriptorShadowLinux::class, OwnedSafDescriptorShadowPfd::class,
        OwnedSafDescriptorShadowResolverPfd::class])
    fun d_ownedResolverReplacesDefaultPfdShadowAgain() {
        try { exercise(3, owned = true) }
        finally { previousWrapperClass = null;nextStep = 0 }
    }

    private fun exercise(step: Int, owned: Boolean) {
        assertEquals("Run every shadow transition in order", step, nextStep++)
        val app: Application = RuntimeEnvironment.getApplication()
        val file = File.createTempFile("saf-shadow-lifecycle-", ".bin", app.cacheDir)
        val provider = Provider(file, owned)
        try {
            file.writeBytes(byteArrayOf(11, 22, 33))
            provider.attachInfo(app, ProviderInfo().apply { authority = AUTHORITY })
            ShadowContentResolver.registerProviderInternal(AUTHORITY, provider)
            val wrapper = checkNotNull(app.contentResolver.openFileDescriptor(URI, "r"))
            wrapper.use {
                assertEquals("android.content.ContentResolver\$ParcelFileDescriptorInner", wrapper.javaClass.name)
                previousWrapperClass?.let {
                    assertSame("Transitions must reuse the same SDK sandbox", it, wrapper.javaClass)
                }
                previousWrapperClass = wrapper.javaClass
                val original = checkNotNull(provider.original)
                val expectedOriginal = if (owned) OwnedSafDescriptorShadowPfd::class.java
                    else ShadowParcelFileDescriptor::class.java
                val expectedWrapper = if (owned) OwnedSafDescriptorShadowResolverPfd::class.java
                    else ShadowParcelFileDescriptor::class.java
                assertSame(expectedOriginal, Shadow.extract<Any>(original).javaClass)
                assertSame("Resolver subclass must use the current shadow map",
                    expectedWrapper, Shadow.extract<Any>(wrapper).javaClass)
                assertTrue(original.fileDescriptor.valid())
                assertSame(original.fileDescriptor, wrapper.fileDescriptor)
                assertEquals(3L, wrapper.statSize)
                if (owned) {
                    assertThrows(IllegalStateException::class.java) { wrapper.checkError() }
                    assertEquals(1L, Os.lseek(wrapper.fileDescriptor, 1, OsConstants.SEEK_SET))
                    val bytes = ByteArray(8)
                    assertEquals(2, Os.read(wrapper.fileDescriptor, bytes, 0, bytes.size))
                    assertArrayEquals(byteArrayOf(22, 33), bytes.copyOf(2))
                    assertEquals(0, Os.read(wrapper.fileDescriptor, bytes, 0, bytes.size))
                    wrapper.checkError()
                } else {
                    ParcelFileDescriptor.AutoCloseInputStream(wrapper).use { input ->
                        assertArrayEquals(byteArrayOf(11, 22, 33), input.readBytes())
                        assertEquals(-1, input.read())
                    }
                }
            }
            assertFalse("Resolver close must close the actual provider descriptor",
                checkNotNull(provider.original).fileDescriptor.valid())
        } finally {
            // Only this fixture's descriptor/file are owned here. Cleanup also runs on assertion failure.
            provider.original?.close()
            check(provider.original?.fileDescriptor?.valid() != true)
            check(file.delete() || !file.exists())
        }
    }

    private class Provider(private val file: File, private val owned: Boolean) : ContentProvider() {
        var original: ParcelFileDescriptor? = null
            private set
        override fun onCreate() = true
        override fun getType(uri: Uri) = "application/octet-stream"
        override fun query(uri: Uri, projection: Array<out String>?, selection: String?,
            selectionArgs: Array<out String>?, sortOrder: String?): Cursor? = null
        override fun openFile(uri: Uri, mode: String): ParcelFileDescriptor {
            check(uri == URI && mode == "r" && original == null)
            return (if (owned) OwnedSafDescriptorIo.open(file)
                else ParcelFileDescriptor.open(file, ParcelFileDescriptor.MODE_READ_ONLY)).also { original = it }
        }
        override fun insert(uri: Uri, values: ContentValues?): Uri? = error("No provider mutations")
        override fun update(uri: Uri, values: ContentValues?, selection: String?, selectionArgs: Array<out String>?): Int =
            error("No provider mutations")
        override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?): Int = error("No provider mutations")
    }

    companion object {
        private const val AUTHORITY = "com.smallthingz.centeral.safshadow.ownedtest"
        private val URI = Uri.parse("content://$AUTHORITY/document/owned")
        private var previousWrapperClass: Class<*>? = null
        private var nextStep = 0
    }
}
