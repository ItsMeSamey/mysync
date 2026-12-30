package com.smallthingz.centeral

import android.app.Application
import android.content.Context
import android.content.ContextWrapper
import com.smallthingz.centeral.transfer.DirectoryChannelShadowBlockGuardOs
import com.smallthingz.centeral.transfer.DirectoryChannelShadowLinux
import com.smallthingz.centeral.transfer.syncPrivateDirectory
import java.io.File
import java.io.IOException
import java.nio.file.Files
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [28, 35], application = Application::class,
    shadows = [DirectoryChannelShadowLinux::class, DirectoryChannelShadowBlockGuardOs::class])
class LocalIntegrationPrivateRootTest {
    private val principal = LocalPackagePrincipal("org.example.managedcaller", 21001, setOf("a".repeat(64)))
    private val owner = LocalProviderOwner("b".repeat(64), "c".repeat(64))
    private val listResources = "{\"operation\":\"list_resources\"}"

    private inner class Native : LocalPackagePermissionNative {
        var requests = 0
        var applies = 0
        override fun currentOwner() = owner
        override fun currentPrincipal(packageName: String) = principal
        override fun request(principal: LocalPackagePrincipal, owner: LocalProviderOwner,
            request: String, policy: LocalIntegrationGrant?): String {
            requests++
            error("An unapproved caller must not reach native resource dispatch")
        }
        override fun apply(owner: LocalProviderOwner, policy: LocalIntegrationGrant): Long {
            applies++
            error("A denied read must not apply a permission grant")
        }
        override fun bootstrap(principal: LocalPackagePrincipal, request: String,
            expectedAccount: String?, expectedProviderGeneration: String?) = "identity-only"
    }

    @Test fun deniedReadThroughAncestorAliasPersistsRequestAndPreservesExistingPolicy() = fixture { base ->
        val physical = File(base, "physical").apply { check(mkdir()) }
        val root = File(physical, "no_backup").apply { check(mkdir()) }
        val alias = File(base, "platform-alias")
        Files.createSymbolicLink(alias.toPath(), physical.toPath())
        val supplied = File(alias, "no_backup")
        val oldFailure = assertThrows(IllegalStateException::class.java) { syncPrivateDirectory(supplied) }
        assertEquals("Transfer journal directory is not a direct directory", oldFailure.message)
        val existingPrincipal = LocalPackagePrincipal("org.example.existing", 21002, setOf("d".repeat(64)))
        val existingGrant = LocalIntegrationGrant(existingPrincipal, owner.accountId, 1, false,
            setOf(LocalIntegrationScope.ManagedSyncRequests), emptyList())
        val existing = LocalPermissionState(2, listOf(LocalGrantEntry(existingGrant, false, owner.providerGeneration)))
        LocalIntegrationStore(context(root)).save(existing)
        val journal = File(root, "local-integration-permissions-v1.json")
        val before = journal.readBytes()
        var directorySyncs = 0
        val aliased = LocalIntegrationStore(context(supplied)) { directory ->
            syncPrivateDirectory(directory)
            directorySyncs++
        }
        assertEquals(existing, aliased.load())
        assertArrayEquals(before, journal.readBytes())
        val native = Native()
        val access = LocalIntegrationAccess(aliased, native)
        assertEquals("identity-only", access.dispatch(principal, owner, "{\"operation\":\"get_identity\"}"))
        assertArrayEquals(before, journal.readBytes())
        assertEquals(0, directorySyncs)
        assertThrows(SecurityException::class.java) { access.dispatch(principal, owner, listResources) }
        assertEquals(1, directorySyncs)
        val saved = aliased.load()
        assertEquals(existing.entries, saved.entries)
        assertEquals(existing.nextRevision, saved.nextRevision)
        assertEquals(listOf(LocalAccessRequest(principal, owner.accountId, "list_resources")), saved.requests)
        val bytes = journal.readBytes()
        assertEquals(saved, LocalIntegrationStore(context(root)).load())
        assertEquals(saved, LocalIntegrationStore(context(supplied)).load())
        assertArrayEquals(bytes, journal.readBytes())
        assertThrows(SecurityException::class.java) { access.dispatch(principal, owner, listResources) }
        assertArrayEquals(bytes, journal.readBytes())
        assertEquals(1, directorySyncs)
        assertEquals(0, native.requests)
        assertEquals(0, native.applies)
    }

    @Test fun linkedRootLeafAndRegularFileRemainRejectedWithoutTouchingData() = fixture { base ->
        val root = File(base, "root").apply { check(mkdir()) }
        val journal = File(root, "local-integration-permissions-v1.json").apply { writeText("retained journal") }
        val link = File(base, "linked-root")
        Files.createSymbolicLink(link.toPath(), root.toPath())
        val regular = File(base, "regular-root").apply { writeText("retained file") }
        for (candidate in listOf(link, regular)) {
            assertThrows(IllegalStateException::class.java) { LocalIntegrationStore(context(candidate)) }
        }
        assertTrue(Files.isSymbolicLink(link.toPath()))
        assertEquals("retained journal", journal.readText())
        assertEquals("retained file", regular.readText())
    }

    @Test fun directorySyncFailureStaysVisibleAndMayLeaveTheRecordedRequest() = fixture { root ->
        val existingPrincipal = LocalPackagePrincipal("org.example.existing", 21002, setOf("d".repeat(64)))
        val existingGrant = LocalIntegrationGrant(existingPrincipal, owner.accountId, 1, false,
            setOf(LocalIntegrationScope.ManagedSyncRequests), emptyList())
        val existing = LocalPermissionState(2, listOf(LocalGrantEntry(existingGrant, false, owner.providerGeneration)))
        LocalIntegrationStore(context(root)).save(existing)
        val failure = IOException("directory durability unconfirmed")
        val store = LocalIntegrationStore(context(root)) { throw failure }
        val native = Native()
        val access = LocalIntegrationAccess(store, native)
        assertSame(failure, assertThrows(IOException::class.java) { access.dispatch(principal, owner, listResources) })
        // The completed AtomicFile write must not be rolled back after its backup was removed.
        // Durability remains unconfirmed, while existing grants and the new request stay recoverable.
        val reopened = LocalIntegrationStore(context(root)).load()
        assertEquals(existing.entries, reopened.entries)
        assertEquals(existing.nextRevision, reopened.nextRevision)
        assertEquals(listOf(LocalAccessRequest(principal, owner.accountId, "list_resources")),
            reopened.requests)
        assertEquals(0, native.requests)
        assertEquals(0, native.applies)
    }

    private fun context(root: File): Context = object : ContextWrapper(RuntimeEnvironment.getApplication()) {
        override fun getNoBackupFilesDir(): File = root
        override fun getApplicationContext(): Context = this
    }
    private fun fixture(action: (File) -> Unit) {
        val root = Files.createTempDirectory("centeral-permission-root-").toFile().canonicalFile
        try { action(root) } finally {
            Files.walk(root.toPath()).use { paths ->
                paths.sorted(java.util.Comparator.reverseOrder()).forEach { Files.deleteIfExists(it) }
            }
        }
    }
}
