package com.smallthingz.centeral.livefolder

import android.app.Application
import android.content.Context
import android.content.ContextWrapper
import com.smallthingz.centeral.transfer.DirectoryChannelShadowBlockGuardOs
import com.smallthingz.centeral.transfer.DirectoryChannelShadowLinux
import java.io.File
import java.nio.file.Files
import java.nio.channels.FileChannel
import java.nio.file.StandardOpenOption
import java.util.UUID
import java.util.concurrent.Callable
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import org.robolectric.annotation.LooperMode

/** Actual private files and off-main allocator calls. A second Context rereads durable state;
 * this does not simulate power loss or qualify a physical process restart/Provider session. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, manifest = Config.NONE,
    shadows = [DirectoryChannelShadowLinux::class, DirectoryChannelShadowBlockGuardOs::class])
@LooperMode(LooperMode.Mode.PAUSED)
class SafUploadSessionAllocatorTest {
    @Test fun sixtyFiveOwnersAndColdContextReuseOneDurableNamespaceWithoutReusingSequences() = fixture { f ->
        val allocated = (1..65).map { index -> f.io {
            SafUploadSessionAllocator.allocate(if (index % 2 == 0) f.contextAgain() else f.context,
                f.owner().copy(accountGeneration = index.toLong(), providerGeneration = if (index % 2 == 0) "d".repeat(64) else "c".repeat(64)))
        } }
        assertEquals(1, allocated.map { it.namespace }.toSet().size)
        assertEquals((1L..65L).toList(), allocated.map { it.sequence })
        val savedBytes=f.receipt().readBytes()
        val record = JSONObject(f.receipt().readText())
        assertEquals(allocated.last().namespace, record.getString("namespace"))
        assertEquals(65L, record.getLong("last_sequence"))
        assertFalse(f.io { SafUploadSessionAllocator.inventory(f.contextAgain()) }.admissionBlocked)
        assertFalse(f.io { SafUploadProcessJournal.inventory(f.contextAgain()) }.admissionBlocked)
        assertArrayEquals(savedBytes,f.receipt().readBytes())
        FileChannel.open(File(f.receipt().parentFile,"allocator.lock").toPath(),StandardOpenOption.WRITE).use { channel ->
            channel.lock().use {
                assertNotNull(f.io { runCatching { SafUploadSessionAllocator.allocate(f.contextAgain(),f.owner()) }.exceptionOrNull() })
                assertArrayEquals(savedBytes,f.receipt().readBytes())
            }
        }
        val next = f.io { SafUploadSessionAllocator.allocate(f.contextAgain(), f.owner()) }
        assertEquals(SafUploadSessionOperation(allocated.first().namespace, 66), next)
    }

    @Test fun partialAndMissingRecordsRemainUntouchedAndBlockColdAdmission() {
        for (kind in listOf("pending", "next", "missing", "wrong-principal")) fixture { f ->
            f.io { SafUploadSessionAllocator.allocate(f.context, f.owner()) }
            val receipt = f.receipt(); val directory = receipt.parentFile!!
            when (kind) {
                "pending" -> File(directory, "allocation.pending").writeText(receipt.readText())
                "next" -> File(directory, "receipt.next").writeText(receipt.readText())
                "missing" -> check(receipt.delete())
                "wrong-principal" -> {
                    val changed = JSONObject(receipt.readText())
                    changed.getJSONObject("principal").put("device", "8".repeat(64)); receipt.writeText(changed.toString())
                }
            }
            val before = directory.listFiles()!!.associate { it.name to it.readBytes().toList() }
            val failure = f.io { runCatching { SafUploadSessionAllocator.allocate(f.contextAgain(), f.owner()) }.exceptionOrNull() }
            assertNotNull(failure)
            val inventory = f.io { SafUploadProcessJournal.inventory(f.contextAgain()) }
            assertTrue(inventory.admissionBlocked && inventory.allocator.admissionBlocked)
            assertEquals(1, inventory.allocator.unresolvedPrincipals.size)
            assertEquals(before, directory.listFiles()!!.associate { it.name to it.readBytes().toList() })
        }
    }

    @Test fun exhaustedSequenceNeverWrapsOrRotatesNamespaceAndPrincipalsRemainSeparate() = fixture { f ->
        val original = f.io { SafUploadSessionAllocator.allocate(f.context, f.owner()) }
        val receipt = f.receipt()
        receipt.writeText(JSONObject(receipt.readText()).put("last_sequence", Long.MAX_VALUE).toString())
        val before = receipt.readBytes()
        val failure = f.io { runCatching { SafUploadSessionAllocator.allocate(f.contextAgain(), f.owner()) }.exceptionOrNull() }
        assertTrue(failure is ArithmeticException)
        assertArrayEquals(before, receipt.readBytes())
        val other = f.io { SafUploadSessionAllocator.allocate(f.context, f.owner().copy(account = "7".repeat(64))) }
        assertEquals(1L, other.sequence)
        assertNotEquals(original.namespace, other.namespace)
        assertEquals(2, File(f.context.noBackupFilesDir, SafUploadSessionAllocator.ROOT).listFiles()!!.size)
    }

    private fun fixture(body: (Fixture) -> Unit) {
        val f = Fixture(); var primary: Throwable? = null
        try { body(f) } catch (failure: Throwable) { primary = failure; throw failure }
        finally {
            try {
                f.executor.shutdown()
                check(f.executor.awaitTermination(10, TimeUnit.SECONDS)) { "Owned allocator worker remains live" }
                Files.walk(f.owned.toPath()).use { paths ->
                    paths.sorted(java.util.Comparator.reverseOrder()).forEach { Files.deleteIfExists(it) }
                }
            } catch (cleanup: Throwable) { if (primary != null) primary.addSuppressed(cleanup) else throw cleanup }
        }
    }
    private class Fixture {
        private val app: Application = RuntimeEnvironment.getApplication()
        val owned = File(app.cacheDir, "upload-sequence-${UUID.randomUUID()}").also { check(it.mkdir()) }
        val executor = Executors.newSingleThreadExecutor()
        private val physical=File(owned,"physical").also { check(it.mkdir()) }
        private val alias=File(owned,"platform-alias").also { Files.createSymbolicLink(it.toPath(),physical.toPath()) }
        val context = contextAgain(false)
        fun contextAgain(aliased: Boolean=true): Context = object : ContextWrapper(app) {
            override fun getApplicationContext(): Context = this
            override fun getNoBackupFilesDir() = File(if(aliased)alias else physical, "private").also { it.mkdirs() }
        }
        fun owner() = SafExportOwner("a".repeat(64), 7, "b".repeat(64), SHARED_FOLDERS_APP, "c".repeat(64), UUID.randomUUID().toString().replace("-", ""))
        fun receipt() = File(context.noBackupFilesDir, SafUploadSessionAllocator.ROOT).listFiles()!!.single().resolve("receipt.json")
        fun <T> io(action: () -> T): T = executor.submit(Callable { action() }).get(10, TimeUnit.SECONDS)
    }
}
