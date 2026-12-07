package com.smallthingz.centeral.network

import android.app.Application
import android.content.ContextWrapper
import android.system.Os
import android.system.OsConstants
import com.smallthingz.centeral.transfer.DirectoryChannelShadowLinux
import com.smallthingz.centeral.transfer.DirectoryChannelShadowBlockGuardOs
import com.smallthingz.centeral.transfer.PRIVATE_OPEN_CLOEXEC
import org.json.JSONObject
import org.junit.After
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import java.io.File
import java.io.FileOutputStream
import java.nio.file.Files

@RunWith(RobolectricTestRunner::class)
@Config(manifest = Config.NONE, application = Application::class, sdk = [35], shadows = [DirectoryChannelShadowLinux::class, DirectoryChannelShadowBlockGuardOs::class])
class VpnJournalTest {
    private val application get() = RuntimeEnvironment.getApplication()
    private val directory get() = File(application.filesDir, "network-vpn")
    private val owner = VpnOwner("a".repeat(64), 1, "original-provider")
    private val exit = VpnExit("b".repeat(64), "exit-device", VpnAccess.INTERNET_ONLY)
    @Before fun isolate() { check(!directory.exists() || directory.deleteRecursively()); application.getSharedPreferences("centeral_network_vpn_cleanup",0).edit().clear().commit() }
    @After fun cleanup() { directory.deleteRecursively() }
    private fun rejected(action: () -> Unit) { try { action(); fail("Expected retained-state rejection") } catch (_: Exception) { } }
    private fun stage(file: File, bytes: ByteArray) {
        if (!directory.exists()) { check(directory.mkdir()); Os.chmod(directory.path,0x1c0) }
        val fd=Os.open(file.path,OsConstants.O_CREAT or OsConstants.O_EXCL or OsConstants.O_WRONLY or PRIVATE_OPEN_CLOEXEC,0x180)
        FileOutputStream(fd).use { it.write(bytes);it.fd.sync() }
    }
    @Test fun pendingDualStackCannotBeReplacedOrRetiredAsIpv4() {
        val journal = VpnJournal(application)
        val pending = journal.allocate(owner, exit.copy(requireIpv6 = true), "2".repeat(32))
        assertEquals(pending, journal.load())
        val other = pending.copy(exit = exit)
        rejected { journal.update(pending, other) }
        rejected { journal.retire(other, true) }
        assertEquals(pending, journal.load())
        journal.retire(pending, true)
        assertFalse(journal.exists())
    }
    @Test fun ancestorAliasKeepsVpnFilesLocationAndReopensTheSamePendingOperation() {
        val base = Files.createTempDirectory("vpn-context-root-").toFile().canonicalFile
        try {
            val physical = File(base, "physical").apply { check(mkdir()) }
            val files = File(physical, "files").apply { check(mkdir()) }
            val noBackup = File(physical, "no_backup").apply { check(mkdir()) }
            val marker = File(noBackup, "keep").apply { writeText("unchanged") }
            val alias = File(base, "platform-alias")
            Files.createSymbolicLink(alias.toPath(), physical.toPath())
            fun context(path: File) = object : ContextWrapper(application) {
                override fun getFilesDir() = path
                override fun getNoBackupFilesDir() = noBackup
                override fun getApplicationContext() = this
            }
            val aliased = context(File(alias, "files"))
            val direct = context(files)
            val journal = VpnJournal(aliased)
            val first = journal.allocate(owner, exit, "1".repeat(32))
            val saved = File(files, "network-vpn/session-state.json")
            val bytes = saved.readBytes()
            assertEquals(first, VpnJournal(direct).load())
            assertEquals(first, VpnJournal(aliased).load())
            assertArrayEquals(bytes, saved.readBytes())
            journal.retire(first, false)
            val next = VpnJournal(direct).allocate(owner, exit, "2".repeat(32))
            assertEquals(first.operation!!.namespace, next.operation!!.namespace)
            assertEquals(first.operation.sequence + 1, next.operation.sequence)
            assertFalse(File(noBackup, "network-vpn").exists())
            assertEquals("unchanged", marker.readText())
        } finally {
            Files.walk(base.toPath()).use { paths ->
                paths.sorted(java.util.Comparator.reverseOrder()).forEach { Files.deleteIfExists(it) }
            }
        }
    }

    @Test fun namespaceSurvivesRetirementAndSequenceCannotBeReused() {
        val journal=VpnJournal(application);val first=journal.allocate(owner,exit,"1".repeat(32))
        rejected { journal.allocate(owner,exit,"2".repeat(32)) }
        journal.retire(first,false)
        val next=VpnJournal(application).allocate(owner,exit,"3".repeat(32))
        assertEquals(first.operation!!.namespace,next.operation!!.namespace);assertEquals(first.operation.sequence+1,next.operation.sequence)
    }
    @Test fun uncertainDispatchCannotBeRetiredFromLocalAbsenceAlone() {
        val journal=VpnJournal(application);val first=journal.allocate(owner,exit,"1".repeat(32));val sent=first.copy(dispatched=true)
        journal.update(first,sent);rejected { journal.retire(sent,false) };assertEquals(sent,journal.load())
        journal.retire(sent,true);assertNull(journal.load())
    }
    @Test fun completeStagedAdmissionRetainsItsExactOperationBeforeRecoveryPublication() {
        val journal=VpnJournal(application);val original=journal.allocate(owner,exit,"1".repeat(32))
        val state=File(directory,"session-state.json");val parsed=JSONObject(state.readText());val pending=parsed.getJSONObject("pending").put("dispatched",true)
        parsed.put("pending",pending);stage(File(state.path+".next"),parsed.toString().toByteArray())
        val recovered=VpnJournal(application).load()!!
        assertEquals(original.operation,recovered.operation);assertTrue(recovered.dispatched);assertFalse(File(state.path+".next").exists())
    }
    @Test fun incompleteUnpublishedUpdateIsKeptAsFailureEvidenceWithoutLosingOriginalPending() {
        val journal=VpnJournal(application);val original=journal.allocate(owner,exit,"1".repeat(32))
        val next=File(directory,"session-state.json.next");stage(next,"{partial".toByteArray())
        assertEquals(original,VpnJournal(application).load());assertFalse(next.exists())
        val evidence=directory.listFiles()!!.single { it.name.startsWith("session-state.json.failed-") }
        assertEquals("{partial",evidence.readText())
    }
    @Test fun anUnknownCompleteStateCannotReplaceTheOriginalNamespace() {
        val journal=VpnJournal(application);journal.allocate(owner,exit,"1".repeat(32));val state=File(directory,"session-state.json")
        val before=state.readBytes();val changed=JSONObject(String(before)).put("namespace","f".repeat(32))
        stage(File(state.path+".next"),changed.toString().toByteArray());rejected { VpnJournal(application).load() }
        assertArrayEquals(before,state.readBytes());assertTrue(File(state.path+".next").exists())
    }
    @Test fun immutableReceiptConflictDoesNotClearPendingOrOverwriteEvidence() {
        val journal=VpnJournal(application);val original=journal.allocate(owner,exit,"1".repeat(32));val id=original.operation!!
        val receipt=File(directory,"retired-${id.namespace}-${id.sequence}.json");stage(receipt,"{\"foreign\":true}".toByteArray())
        rejected { journal.retire(original,false) };assertEquals(original,journal.load());assertEquals("{\"foreign\":true}",receipt.readText())
    }
    @Test fun malformedPendingTypeCannotBecomeAnEmptyAdmissionSlot() {
        val journal=VpnJournal(application);journal.allocate(owner,exit,"1".repeat(32));val state=File(directory,"session-state.json")
        val before=state.readBytes();val changed=JSONObject(String(before)).put("pending","unknown retained owner")
        stage(File(state.path+".next"),changed.toString().toByteArray());rejected { VpnJournal(application).allocate(owner,exit,"2".repeat(32)) }
        assertArrayEquals(before,state.readBytes());assertTrue(File(state.path+".next").exists())
    }
    @Test fun coercedSequenceCannotAuthorizeAnOperation() {
        val journal=VpnJournal(application);val first=journal.allocate(owner,exit,"1".repeat(32))
        val pending=first.json();pending.getJSONObject("operation_id").put("sequence","1")
        rejected { VpnPending.parse(pending) };assertEquals(first,journal.load())
    }
}
