package com.smallthingz.centeral.transfer

import android.app.Application
import android.content.Context
import android.content.ContextWrapper
import java.io.File
import java.nio.file.Files
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [26, 35], application = Application::class,
    shadows = [DirectoryChannelShadowLinux::class, DirectoryChannelShadowBlockGuardOs::class])
class TransferPrivateRootTest {
    @Test fun ancestorAliasResolvesSameRootAndReopensExistingStoresWithoutChangingBytes() = fixture { base ->
        val physical = File(base, "physical").apply { check(mkdir()) }
        val root = File(physical, "no_backup").apply { check(mkdir()) }
        val alias = File(base, "platform-alias")
        Files.createSymbolicLink(alias.toPath(), physical.toPath())
        val supplied = File(alias, "no_backup")
        // This is the exact pre-open predicate behind the observed phone error.
        val oldFailure = assertThrows(IllegalStateException::class.java) { syncPrivateDirectory(supplied) }
        assertEquals("Transfer journal directory is not a direct directory", oldFailure.message)
        val direct = context(root)
        val aliased = context(supplied)
        assertEquals(root, transferPrivateRoot(aliased))
        val record = JSONObject().put("id", "44".repeat(16)).put("local_account", "11".repeat(32))
            .put("peer_account", "22".repeat(32)).put("peer_device", "33".repeat(32))
            .put("source_uri", "content://owned.documents/report").put("flags", 1).put("state", "preparing")
        TransferQueueStore(direct).write(listOf(record))
        val binding = TransferBinding("com.smallthingz.centeral.files.qa", "11".repeat(32),
            "22".repeat(32), "33".repeat(32), TransferOffer("44".repeat(16), "report.txt", 3, "ab".repeat(32)))
        IncomingTransferHistory(direct).apply {
            reserve(binding)
            record(binding, IncomingTransferDecision.Declined)
        }
        SafTransferStorage(direct)
        val stage = File(root, "file-transfers-v1/retained-stage.bin").apply { writeBytes(byteArrayOf(1, 2, 3)) }
        val queue = File(root, "file-transfer-selections-v1/queue.json")
        val decisions = File(root, "file-transfer-incoming-decisions-v1/decisions.json")
        val queueBytes = queue.readBytes()
        val decisionBytes = decisions.readBytes()
        assertEquals(record.toString(), TransferQueueStore(aliased).read().single().toString())
        assertEquals(IncomingTransferDecision.Declined, IncomingTransferHistory(aliased).decision(binding))
        SafTransferStorage(aliased)
        assertArrayEquals(queueBytes, queue.readBytes())
        assertArrayEquals(decisionBytes, decisions.readBytes())
        assertArrayEquals(byteArrayOf(1, 2, 3), stage.readBytes())
    }

    @Test fun rootLeafSymlinkAndRegularFileRemainRejected() = fixture { base ->
        val directory = File(base, "real").apply { check(mkdir()) }
        val link = File(base, "linked-root")
        Files.createSymbolicLink(link.toPath(), directory.toPath())
        val file = File(base, "file-root").apply { writeText("kept") }
        for (candidate in listOf(link, file)) {
            assertThrows(IllegalStateException::class.java) { transferPrivateRoot(context(candidate)) }
        }
        assertEquals("kept", file.readText())
        assertTrue(Files.isSymbolicLink(link.toPath()))
    }

    @Test fun everyStoreRejectsLinkedOrNonDirectoryJournalChildWithoutTouchingTarget() = fixture { base ->
        val stores: List<Pair<String, (Context) -> Unit>> = listOf(
            "file-transfers-v1" to { context -> SafTransferStorage(context) },
            "file-transfer-selections-v1" to { context -> TransferQueueStore(context) },
            "file-transfer-incoming-decisions-v1" to { context -> IncomingTransferHistory(context) },
        )
        for ((name, construct) in stores) {
            val root = File(base, name).apply { check(mkdir()) }
            val outside = File(base, "$name-outside").apply { check(mkdir()) }
            val marker = File(outside, "keep").apply { writeText("unchanged") }
            val child = File(root, name)
            Files.createSymbolicLink(child.toPath(), outside.toPath())
            assertThrows(IllegalStateException::class.java) { construct(context(root)) }
            assertEquals("unchanged", marker.readText())
            Files.delete(child.toPath())
            child.writeText("not a directory")
            assertThrows(IllegalStateException::class.java) { construct(context(root)) }
            assertEquals("not a directory", child.readText())
        }
    }

    private fun context(root: File): Context = object : ContextWrapper(RuntimeEnvironment.getApplication()) {
        override fun getNoBackupFilesDir(): File = root
        override fun getApplicationContext(): Context = this
    }
    private fun fixture(action: (File) -> Unit) {
        val root = Files.createTempDirectory("centeral-transfer-root-").toFile().canonicalFile
        try { action(root) } finally {
            Files.walk(root.toPath()).use { paths ->
                paths.sorted(java.util.Comparator.reverseOrder()).forEach { Files.deleteIfExists(it) }
            }
        }
    }
}
