package com.smallthingz.centeral

import android.content.ContextWrapper
import com.smallthingz.centeral.transfer.DirectoryChannelShadowBlockGuardOs
import com.smallthingz.centeral.transfer.DirectoryChannelShadowLinux
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import java.io.File

@RunWith(RobolectricTestRunner::class)
@Config(manifest = Config.NONE, sdk = [35],
    shadows = [DirectoryChannelShadowLinux::class, DirectoryChannelShadowBlockGuardOs::class])
class LocalIntegrationStoreTest {
    @get:Rule val temporary = TemporaryFolder()
    private fun store(root: File, sync: (File) -> Unit = {}) = LocalIntegrationStore(object : ContextWrapper(RuntimeEnvironment.getApplication()) {
        override fun getNoBackupFilesDir(): File = root
    }, sync)
    private fun journal(root: File) = File(root, "local-integration-permissions-v1.json")

    @Test fun onlyProvenAbsentJournalStartsEmptyAndDirectoryIsAnError() {
        val root = temporary.newFolder("permissions")
        val storage = store(root)
        assertEquals(LocalPermissionState(), storage.load())
        assertTrue(journal(root).mkdir())
        assertThrows(Exception::class.java) { storage.load() }
        assertTrue(journal(root).isDirectory)
    }

    @Test fun unfinishedInitialSaveNeverBecomesAnEmptyApprovalStore() {
        val root = temporary.newFolder("pending")
        val pending = File(journal(root).path + ".new")
        pending.writeText("incomplete")
        assertThrows(IllegalStateException::class.java) { store(root).load() }
        assertEquals("incomplete", pending.readText())
        assertFalse(journal(root).exists())
    }

    @Test fun storedPendingPolicyAndAtomicBackupRetainExactIdentity() {
        val root = temporary.newFolder("roundtrip")
        var directorySyncs = 0
        val storage = store(root) { directory -> assertEquals(root, directory); directorySyncs++ }
        val principal = LocalPackagePrincipal("org.example.client", 21001, setOf("a".repeat(64)))
        val policy = LocalIntegrationGrant(principal, "b".repeat(64), 1, false,
            setOf(LocalIntegrationScope.ManagedSyncRequests), emptyList())
        val expected = LocalPermissionState(2, listOf(LocalGrantEntry(policy, true, null)))
        storage.save(expected)
        assertEquals(1, directorySyncs)
        assertEquals(expected, storage.load())
        val backup = File(journal(root).path + ".bak")
        assertTrue(journal(root).renameTo(backup))
        journal(root).writeText("broken successor")
        assertEquals(expected, storage.load())
        // The injected sync callback verifies wiring, not crash durability on a physical device.
    }
}
