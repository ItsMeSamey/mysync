package com.smallthingz.centeral.livefolder

import com.smallthingz.centeral.network.sameJson

import android.app.Application
import android.content.Context
import android.system.ErrnoException
import android.system.Os
import android.system.OsConstants
import com.smallthingz.centeral.transfer.DirectoryChannelShadowLinux
import com.smallthingz.centeral.transfer.DirectoryChannelShadowBlockGuardOs
import org.robolectric.RuntimeEnvironment
import java.io.File
import java.io.FileDescriptor
import java.util.UUID
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import org.robolectric.annotation.Implementation
import org.robolectric.annotation.Implements

@RunWith(RobolectricTestRunner::class)
@Config(sdk=[35],application=Application::class,manifest=Config.NONE,
    shadows=[RequesterJournalDirectoryShadow::class,DirectoryChannelShadowBlockGuardOs::class])
class SafRequesterJournalTest {
    private fun binding(nonce: String) = JSONObject().put("owner",JSONObject().put("nonce",nonce))
        .put("operation",JSONObject().put("namespace",nonce).put("sequence",1)).toString()
    private fun nonce()=UUID.randomUUID().toString().replace("-","")
    private fun root(context: Context, nonce: String)=File(context.noBackupFilesDir,"shared-folders-requesters-v1/$nonce")
    private fun rejects(action: ()->Unit) { var failure: Throwable?=null;try { action() } catch(t: Throwable) { failure=t };assertNotNull(failure) }

    @Test fun originalIntentAndPendingReceiptAreDurableBeforeDispatch() {
        val context=RuntimeEnvironment.getApplication();val nonce=nonce()
        val journal=SafRequesterJournal(context,binding(nonce))
        try {
            journal.initialize()
            val before=JSONObject(File(root(context,nonce),"receipt.json").readText())
            assertEquals("prepared",before.getString("phase"));assertTrue(before.isNull("pending"))
            val invocation=JSONObject().put("sequence",1).put("command","open")
            journal.record("command_pending") { it.put("pending",invocation) }
            val persisted=JSONObject(File(root(context,nonce),"receipt.json").readText())
            assertTrue(persisted.getJSONObject("binding").sameJson(JSONObject(binding(nonce))))
            assertTrue(persisted.getJSONObject("pending").sameJson(invocation))
            // The actual original binding survives integer serialization and object key order,
            // but a different scalar type or an extra explicit-null field is not that binding.
            val originalBinding = persisted.getJSONObject("binding")
            val integerEquivalent = JSONObject().put("operation", JSONObject().put("sequence", 1L).put("namespace", nonce))
                .put("owner", JSONObject().put("nonce", nonce))
            assertTrue(originalBinding.sameJson(integerEquivalent))
            for (changed in listOf<Any>(1.0, "1", true)) {
                val wrongType = JSONObject(integerEquivalent.toString())
                wrongType.getJSONObject("operation").put("sequence", changed)
                assertFalse(originalBinding.sameJson(wrongType))
            }
            assertFalse(originalBinding.sameJson(JSONObject(integerEquivalent.toString()).put("extra", JSONObject.NULL)))
            assertFalse(persisted.getBoolean("operation_retired"))
            journal.closeWithoutNativeEffect()
            assertFalse(journal.noEffectClosureRecorded()) // A retained pending intent is not no-native proof.
        } finally { journal.closeWithoutNativeEffect();root(context,nonce).deleteRecursively() }
    }

    @Test fun failedInitializationClosesLocallyWithoutInventingDurableNoNativeProof() {
        val context=RuntimeEnvironment.getApplication();val nonce=nonce()
        val directory=root(context,nonce)
        val journal=SafRequesterJournal(context,binding(nonce))
        val replacement=SafRequesterJournal(context,binding(nonce))
        val channelsBefore=DirectoryChannelShadowLinux.openChannelCount()
        RequesterJournalDirectoryShadow.failDirectory=directory.parentFile!!.path
        try {
            val failure=assertThrows(ErrnoException::class.java) { journal.initialize() }
            assertEquals(OsConstants.EBADF,failure.errno)
            val descriptor=checkNotNull(RequesterJournalDirectoryShadow.failedDescriptor)
            assertNull(RequesterJournalDirectoryShadow.failDirectory)
            assertTrue(DirectoryChannelShadowLinux.channelWasOpen(descriptor))
            assertFalse(DirectoryChannelShadowLinux.channelIsOpen(descriptor))
            assertTrue(DirectoryChannelShadowLinux.closeWasRecorded(descriptor))
            assertEquals(channelsBefore,DirectoryChannelShadowLinux.openChannelCount())
            assertTrue(directory.isDirectory)
            assertEquals(emptyList<String>(),checkNotNull(directory.list()).toList())
            val identity=Os.lstat(directory.path)
            assertNull(journal.snapshot());assertFalse(journal.isHealthy())
            journal.closeWithoutNativeEffect();journal.closeWithoutNativeEffect()
            assertFalse(journal.noEffectClosureRecorded());assertFalse(journal.closureRecorded())
            rejects { replacement.initialize() }
            replacement.closeWithoutNativeEffect()
            assertFalse(replacement.noEffectClosureRecorded())
            val retained=Os.lstat(directory.path)
            assertEquals(identity.st_dev,retained.st_dev);assertEquals(identity.st_ino,retained.st_ino)
            assertEquals(emptyList<String>(),checkNotNull(directory.list()).toList())
        } finally {
            RequesterJournalDirectoryShadow.failDirectory=null
            RequesterJournalDirectoryShadow.failedDescriptor=null
            replacement.closeWithoutNativeEffect();journal.closeWithoutNativeEffect()
            directory.deleteRecursively()
        }
    }

    @Test fun noNativeClosureRequiresTheSavedReceiptAndReleasedHandles() {
        val context=RuntimeEnvironment.getApplication();val nonce=nonce()
        val journal=SafRequesterJournal(context,binding(nonce))
        try {
            journal.initialize();assertFalse(journal.noEffectClosureRecorded())
            journal.closeWithoutNativeEffect()
            val receipt=JSONObject(File(root(context,nonce),"receipt.json").readText())
            assertTrue(receipt.getJSONObject("binding").sameJson(JSONObject(binding(nonce))))
            assertEquals("no_native_effect",receipt.getString("phase"))
            assertTrue(receipt.has("pending") && receipt.isNull("pending"))
            assertFalse(receipt.getBoolean("local_session_closed"))
            assertFalse(receipt.getBoolean("operation_retired"))
            assertTrue(journal.noEffectClosureRecorded());assertFalse(journal.closureRecorded())
            assertFalse(journal.isHealthy())
            val bytes=File(root(context,nonce),"receipt.json").readBytes()
            journal.closeWithoutNativeEffect()
            assertArrayEquals(bytes,File(root(context,nonce),"receipt.json").readBytes())
            assertTrue(journal.noEffectClosureRecorded())
        } finally { journal.closeWithoutNativeEffect();root(context,nonce).deleteRecursively() }
    }

    @Test fun failedNoNativeReceiptWriteCannotBecomeDurableClosure() {
        val context=RuntimeEnvironment.getApplication();val nonce=nonce()
        val journal=SafRequesterJournal(context,binding(nonce))
        try {
            journal.initialize();assertTrue(journal.isHealthy())
            val previous=File(root(context,nonce),"receipt.json").readBytes()
            assertTrue(File(root(context,nonce),"receipt.next").mkdir())
            rejects { journal.closeWithoutNativeEffect() }
            assertTrue(journal.snapshot()!!.getBoolean("receipt_uncertain"))
            assertFalse(journal.noEffectClosureRecorded());assertFalse(journal.closureRecorded())
            assertArrayEquals(previous,File(root(context,nonce),"receipt.json").readBytes())
            journal.closeWithoutNativeEffect()
            assertFalse(journal.noEffectClosureRecorded());assertFalse(journal.closureRecorded())
            assertArrayEquals(previous,File(root(context,nonce),"receipt.json").readBytes())
            assertTrue(File(root(context,nonce),"receipt.next").isDirectory)
        } finally { journal.closeWithoutNativeEffect();root(context,nonce).deleteRecursively() }
    }

    @Test fun uncertainWriteNeverBecomesHealthyByReadbackOrSecondRecord() {
        val context=RuntimeEnvironment.getApplication();val nonce=nonce()
        val journal=SafRequesterJournal(context,binding(nonce))
        try {
            journal.initialize()
            val previous=File(root(context,nonce),"receipt.json").readBytes()
            assertTrue(File(root(context,nonce),"receipt.next").mkdir())
            rejects { journal.record("command_pending") { it.put("pending",JSONObject().put("sequence",1)) } }
            assertFalse(journal.isHealthy());assertTrue(journal.snapshot()!!.getBoolean("receipt_uncertain"))
            assertArrayEquals(previous,File(root(context,nonce),"receipt.json").readBytes())
            rejects { journal.record("settled") { it.put("local_session_closed",true).put("operation_retired",true) } }
            // This test never entered native capture. Local handles may close, while the uncertain
            // receipt still cannot be promoted to a durable session or journal settlement.
            journal.closeWithoutNativeEffect();assertFalse(journal.noEffectClosureRecorded())
            assertFalse(journal.closureRecorded())
        } finally { journal.closeWithoutNativeEffect();root(context,nonce).deleteRecursively() }
    }

    @Test fun existingNonceCannotBeReplacedByAnotherJournalOwner() {
        val context=RuntimeEnvironment.getApplication();val nonce=nonce()
        val original=SafRequesterJournal(context,binding(nonce));val replacement=SafRequesterJournal(context,binding(nonce))
        try {
            original.initialize();val bytes=File(root(context,nonce),"receipt.json").readBytes()
            rejects { replacement.initialize() }
            assertArrayEquals(bytes,File(root(context,nonce),"receipt.json").readBytes())
            assertTrue(original.isHealthy())
        } finally { replacement.closeWithoutNativeEffect();original.closeWithoutNativeEffect();root(context,nonce).deleteRecursively() }
    }

    @Test fun providerClosureDoesNotBecomeDurableUntilJournalAndLocalHandlesSettle() {
        val context=RuntimeEnvironment.getApplication();val nonce=nonce()
        val journal=SafRequesterJournal(context,binding(nonce))
        try {
            journal.initialize();rejects { journal.closeAfterSettled() };assertFalse(journal.closureRecorded())
            journal.record("settled") { it.put("local_session_closed",true).put("operation_retired",true) }
            assertFalse(journal.closureRecorded());journal.closeAfterSettled();assertTrue(journal.closureRecorded())
        } finally { if(!journal.closureRecorded()) journal.closeWithoutNativeEffect();root(context,nonce).deleteRecursively() }
    }
}

/** Fault only the exact fixture's post-mkdir directory-sync descriptor, using its real host channel. */
@Implements(className="libcore.io.Linux",minSdk=26,isInAndroidSdk=false)
class RequesterJournalDirectoryShadow : DirectoryChannelShadowLinux() {
    @Implementation
    override fun open(path: String,flags: Int,mode: Int): FileDescriptor {
        val descriptor=super.open(path,flags,mode)
        if(path==failDirectory) {
            failDirectory=null
            failedDescriptor=descriptor
            DirectoryChannelShadowLinux.closeChannelForFailureTest(descriptor)
        }
        return descriptor
    }
    companion object {
        var failDirectory: String?=null
        var failedDescriptor: FileDescriptor?=null
    }
}
