package com.smallthingz.centeral.livefolder

import android.app.Application
import android.content.Context
import android.content.ContextWrapper
import com.smallthingz.centeral.network.sameJson
import com.smallthingz.centeral.transfer.DirectoryChannelShadowBlockGuardOs
import com.smallthingz.centeral.transfer.DirectoryChannelShadowLinux
import java.io.File
import java.nio.file.Files
import java.util.UUID
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk=[35],application=Application::class,manifest=Config.NONE,
    shadows=[DirectoryChannelShadowLinux::class,DirectoryChannelShadowBlockGuardOs::class])
class SafUploadNativeJournalTest {
    private fun id()=UUID.randomUUID().toString().replace("-","")
    @Test fun originalUploadNamespaceAndFullChunkIntentSurviveBeforeDispatch() = fixture { application ->
        legacyProfileRemainsBoundedAndCapabilitiesCannotWidenNegotiation()
        val nonce=id();val namespace=id();assertNotEquals(nonce,namespace)
        val binding=JSONObject().put("owner",JSONObject().put("nonce",nonce))
            .put("target",JSONObject().put("export_id","original"))
            .put("operation",JSONObject().put("namespace",namespace).put("sequence",1))
        val journal=SafUploadNativeJournal(application,binding.toString())
        val directory=File(application.noBackupFilesDir,"shared-folders-upload-native-v1/$nonce")
        try {
            journal.initialize()
            val profile=SafUploadProfile("stream_v2",64L*1024*1024,65503)
            journal.selectProfile(profile)
            journal.selectProfile(profile)
            assertThrows(IllegalStateException::class.java) { journal.selectProfile(SafUploadProfile.Legacy) }
            val action=JSONObject().put("command","chunk").put("expected_request_id",2)
                .put("operation",1).put("offset",0).put("length",65503)
                .put("sha256","a".repeat(64)).put("timeout_ms",30000)
            val invocation=JSONObject().put("binding",binding).put("sequence",3).put("action",action)
            journal.record("command_pending") { it.put("pending",invocation) }
            val saved=JSONObject(File(directory,"receipt.json").readText())
            assertTrue(saved.getJSONObject("pending").sameJson(invocation))
            assertEquals(profile,SafUploadProfile.parse(saved.getJSONObject("upload_profile")))
            assertTrue(saved.getJSONObject("upload_limits").sameJson(profile.limits()))
            assertTrue(invocation.toString().toByteArray().size < 1024)
            assertFalse(saved.getJSONObject("pending").getJSONObject("action").has("bytes"))
            assertEquals(namespace,saved.getJSONObject("binding").getJSONObject("operation").getString("namespace"))
            assertFalse(File(application.noBackupFilesDir,"shared-folders-requesters-v1/$nonce").exists())
            assertFalse(saved.getBoolean("operation_retired"))
        } finally { journal.closeWithoutNativeEffect();directory.deleteRecursively() }
    }
    private fun legacyProfileRemainsBoundedAndCapabilitiesCannotWidenNegotiation() {
        val caps=JSONObject().put("kind","capabilities").put("max_file_bytes",16L*1024*1024)
            .put("max_chunk_bytes",8192).put("new_file_only",true)
        assertEquals(SafUploadCapabilities(16L*1024*1024,8192),SafUploadCapabilities.parse(caps))
        caps.put("max_file_bytes",64L*1024*1024).put("max_chunk_bytes",65503)
        assertThrows(IllegalArgumentException::class.java) { SafUploadCapabilities.parse(caps) }
        val selected=SafUploadProfile("stream_v2",64L*1024*1024,65503)
        assertEquals(selected,SafUploadProfile.parse(selected.json()))
        assertEquals(65503,SafUploadCapabilities.parse(caps,selected).maxChunkBytes)
        assertThrows(IllegalArgumentException::class.java) { SafUploadProfile("legacy_v1",64L*1024*1024,65503) }
    }
    @Test fun lostReceiptWriteRetainsNativeClosureDebtInsteadOfBecomingHealthyFromOldBytes() = fixture { application ->
        val nonce=id()
        val binding=JSONObject().put("owner",JSONObject().put("nonce",nonce))
            .put("operation",JSONObject().put("namespace",id()).put("sequence",1)).toString()
        val journal=SafUploadNativeJournal(application,binding)
        val directory=File(application.noBackupFilesDir,"shared-folders-upload-native-v1/$nonce")
        try {
            journal.initialize();val before=File(directory,"receipt.json").readBytes()
            assertTrue(File(directory,"receipt.next").mkdir())
            var failure: Throwable?=null
            try { journal.record("settled") { it.put("local_session_closed",true).put("operation_retired",true) } }
            catch(caught: Throwable) { failure=caught }
            assertNotNull(failure);assertFalse(journal.isHealthy());assertFalse(journal.closureRecorded())
            assertArrayEquals(before,File(directory,"receipt.json").readBytes())
            journal.closeWithoutNativeEffect();assertFalse(journal.noEffectClosureRecorded())
        } finally { journal.closeWithoutNativeEffect();directory.deleteRecursively() }
    }
    private fun fixture(action: (Context) -> Unit) {
        val app: Application=RuntimeEnvironment.getApplication()
        val owned=Files.createTempDirectory(app.cacheDir.toPath(),"upload-native-alias-").toFile().canonicalFile
        try {
            val physical=File(owned,"physical").also { check(it.mkdir()) }
            val root=File(physical,"private").also { check(it.mkdir()) }
            val alias=File(owned,"platform-alias")
            Files.createSymbolicLink(alias.toPath(),physical.toPath())
            val context=object : ContextWrapper(app) {
                override fun getApplicationContext(): Context=this
                override fun getNoBackupFilesDir()=File(alias,"private")
            }
            assertEquals(root,context.noBackupFilesDir.canonicalFile)
            assertNotEquals(context.noBackupFilesDir.absoluteFile,context.noBackupFilesDir.canonicalFile)
            action(context)
        } finally {
            Files.walk(owned.toPath()).use { paths ->
                paths.sorted(java.util.Comparator.reverseOrder()).forEach { Files.deleteIfExists(it) }
            }
        }
    }
}
