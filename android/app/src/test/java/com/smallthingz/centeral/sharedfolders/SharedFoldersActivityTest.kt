package com.smallthingz.centeral.sharedfolders

import android.app.Activity
import android.app.Application
import android.content.Intent
import android.os.Bundle
import android.os.Looper
import androidx.activity.ComponentActivity
import com.smallthingz.centeral.livefolder.*
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.LooperMode

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, manifest = Config.NONE)
@LooperMode(LooperMode.Mode.PAUSED)
class SharedFoldersActivityTest {
    class PickerActivity : ComponentActivity()
    private fun claim(operation: String) : SharedFoldersDestinationClaim {
        val owner = SafExportOwner("a".repeat(64), 4, "b".repeat(64), SHARED_FOLDERS_APP, "c".repeat(64), operation)
        val resource = SafExportResource(SHARED_FOLDERS_APP, "resource", "d".repeat(64))
        val binding = SafCopyBinding(owner, "e".repeat(64), "f".repeat(64), resource, "session-original", "export", 2, "file", operation)
        return SharedFoldersDestinationClaim(operation, SafCopyPickerRequest(binding, "application/octet-stream", "notes.txt"))
    }

    @Test fun actualRegistryReturnsOnlyOriginalSessionRequest() {
        val activity = Robolectric.buildActivity(PickerActivity::class.java).create().start().resume()
        val received = mutableListOf<SharedFoldersDestinationClaim>()
        val abandoned = mutableListOf<SharedFoldersDestinationClaim>()
        val picker = SharedFoldersActivity.attach(activity.get(), null, { original, _ -> received += original }, abandoned::add)
        try {
            val original = claim("1".repeat(32))
            picker.launch(original)
            val started = checkNotNull(shadowOf(activity.get()).nextStartedActivityForResult)
            assertEquals(Intent.ACTION_CREATE_DOCUMENT, started.intent.action)
            assertTrue(activity.get().activityResultRegistry.dispatchResult(started.requestCode, Activity.RESULT_OK, Intent()))
            assertEquals(listOf(original), received)
            assertEquals("session-original", received.single().request.binding.session)
            shadowOf(Looper.getMainLooper()).idle()
            assertTrue(abandoned.isEmpty())
            val tree = SafFolderPickerClaim(original.request.binding.owner, "tree-next")
            val intent = tree.intent()
            assertEquals(Intent.ACTION_OPEN_DOCUMENT_TREE, intent.action)
            assertEquals(0, intent.flags and Intent.FLAG_GRANT_WRITE_URI_PERMISSION)
            assertTrue(intent.flags and Intent.FLAG_GRANT_READ_URI_PERMISSION != 0)
            assertTrue(intent.flags and Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION != 0)
            assertTrue(intent.flags and Intent.FLAG_GRANT_PREFIX_URI_PERMISSION != 0)
        } finally { picker.destroy(true); activity.pause().stop().destroy() }
    }

    @Test fun recreationRestoresPendingResultWithoutSecondLaunch() {
        val first = Robolectric.buildActivity(PickerActivity::class.java).create().start().resume()
        val received = mutableListOf<SharedFoldersDestinationClaim>()
        val original = claim("2".repeat(32))
        val tree = SafFolderPickerClaim(original.request.binding.owner, "tree-original")
        val treeResults = mutableListOf<SafFolderPickerClaim>()
        val picker = SharedFoldersActivity.attach(first.get(), null, { _, _ -> fail("Destination callback") }, { fail("Recreation is not abandonment") },
            { _, _ -> fail("Old tree callback") }, { fail("Recreation is not abandonment") })
        val saved = Bundle()
        picker.launchTree(tree, tree.intent())
        val requestCode = checkNotNull(shadowOf(first.get()).nextStartedActivityForResult).requestCode
        picker.save(saved); first.saveInstanceState(saved)
        picker.destroy(false); first.pause().stop().destroy()
        val second = Robolectric.buildActivity(PickerActivity::class.java).create(saved)
        assertTrue(second.get().activityResultRegistry.dispatchResult(requestCode, Activity.RESULT_CANCELED, null))
        val restored = SharedFoldersActivity.attach(second.get(), saved, { selected, _ -> received += selected }, { fail("Already delivered") },
            { selected, _ -> treeResults += selected }, { fail("Already delivered") })
        try {
            assertTrue(received.isEmpty())
            assertSame(tree, treeResults.single())
            second.start().resume()
            assertNull(shadowOf(second.get()).nextStartedActivityForResult)
            shadowOf(Looper.getMainLooper()).idle()
            assertEquals(1, treeResults.size)
        } finally { restored.destroy(true); second.pause().stop().destroy() }
    }

    @Test fun undeliveredRequestCannotBeReplacedAndFinalDestroyKeepsOriginalCleanup() {
        val activity = Robolectric.buildActivity(PickerActivity::class.java).create().start().resume()
        val abandoned = mutableListOf<SharedFoldersDestinationClaim>()
        val picker = SharedFoldersActivity.attach(activity.get(), null, { _, _ -> fail("No result") }, abandoned::add)
        val original = claim("3".repeat(32))
        try {
            picker.launch(original)
            shadowOf(activity.get()).nextStartedActivityForResult
            assertThrows(IllegalStateException::class.java) { picker.launch(claim("4".repeat(32))) }
            val tree = SafFolderPickerClaim(original.request.binding.owner, "tree-blocked")
            assertThrows(IllegalStateException::class.java) { picker.launchTree(tree, tree.intent()) }
            assertNull(shadowOf(activity.get()).nextStartedActivityForResult)
            picker.destroy(true)
            assertEquals(listOf(original), abandoned)
            picker.destroy(true)
            assertEquals(1, abandoned.size)
        } finally { picker.destroy(true); activity.pause().stop().destroy() }
    }

    @Test fun secondStandardActivityDoesNotStealOrRelaunchFirstPendingRequest() {
        val first = Robolectric.buildActivity(PickerActivity::class.java).create().start().resume()
        val firstResults = mutableListOf<SharedFoldersDestinationClaim>()
        val firstPicker = SharedFoldersActivity.attach(first.get(), null, { request, _ -> firstResults += request }, {})
        var changes = 0
        val attachments = SharedFoldersPickerAttachments { changes++ }
        val firstAttachment = attachments.attach(firstPicker::launch)
        firstAttachment.resume()
        val original = claim("5".repeat(32))
        checkNotNull(attachments.current).launch(original)
        val requestCode = checkNotNull(shadowOf(first.get()).nextStartedActivityForResult).requestCode
        firstAttachment.pause(); first.pause().stop()
        val second = Robolectric.buildActivity(PickerActivity::class.java).create().start().resume()
        val secondResults = mutableListOf<SharedFoldersDestinationClaim>()
        val secondPicker = SharedFoldersActivity.attach(second.get(), null, { request, _ -> secondResults += request }, {})
        val secondAttachment = attachments.attach(secondPicker::launch)
        try {
            secondAttachment.resume()
            assertSame(secondAttachment, attachments.current)
            assertNull(shadowOf(second.get()).nextStartedActivityForResult)
            assertTrue(first.get().activityResultRegistry.dispatchResult(requestCode, Activity.RESULT_CANCELED, null))
            assertEquals(listOf(original), firstResults)
            assertTrue(secondResults.isEmpty())
            assertSame(secondAttachment, attachments.current)
            secondAttachment.pause()
            assertNull(attachments.current)
            firstAttachment.resume()
            assertSame(firstAttachment, attachments.current)
            assertNull(shadowOf(first.get()).nextStartedActivityForResult)
            assertTrue(changes >= 6)
        } finally {
            firstAttachment.close(); secondAttachment.close()
            firstPicker.destroy(true); secondPicker.destroy(true)
            first.destroy(); second.pause().stop().destroy()
        }
    }

    private fun sourceClaim(operation: String): SharedFoldersSourceClaim {
        val original = claim(operation).request.binding
        val target = FolderRequesterTarget("e".repeat(64), "f".repeat(64),
            SafExportResource(SHARED_FOLDERS_APP, "resource", "d".repeat(64)), "export", 2)
        return SharedFoldersSourceClaim(operation, SafUploadPickerRequest(
            SafUploadSourceClaim(original.owner, target, "upload-original", "source-$operation"), "upload-root", "new.txt"))
    }

    @Test fun sourcePickerIsReadOnlyAndCannotReplaceOtherOriginalRoutes() {
        val activity = Robolectric.buildActivity(PickerActivity::class.java).create().start().resume()
        val results = mutableListOf<SharedFoldersSourceClaim>()
        val abandoned = mutableListOf<SharedFoldersSourceClaim>()
        val picker = SharedFoldersActivity.attach(activity.get(), null, { _, _ -> fail("Destination result") }, {},
            sourceResult = { original, _ -> results += original }, sourceAbandoned = abandoned::add)
        val original = sourceClaim("6".repeat(32))
        try {
            picker.launchSource(original)
            val started = checkNotNull(shadowOf(activity.get()).nextStartedActivityForResult)
            assertEquals(Intent.ACTION_OPEN_DOCUMENT, started.intent.action)
            assertTrue(started.intent.categories?.contains(Intent.CATEGORY_OPENABLE) == true)
            assertEquals(Intent.FLAG_GRANT_READ_URI_PERMISSION, started.intent.flags)
            assertFalse(started.intent.getBooleanExtra(Intent.EXTRA_ALLOW_MULTIPLE, false))
            assertThrows(IllegalStateException::class.java) { picker.launchSource(sourceClaim("7".repeat(32))) }
            assertThrows(IllegalStateException::class.java) { picker.launch(claim("8".repeat(32))) }
            val tree = SafFolderPickerClaim(original.request.claim.owner, "tree-blocked")
            assertThrows(IllegalStateException::class.java) { picker.launchTree(tree, tree.intent()) }
            assertNull(shadowOf(activity.get()).nextStartedActivityForResult)
            assertTrue(activity.get().activityResultRegistry.dispatchResult(started.requestCode, Activity.RESULT_OK, Intent()))
            assertSame(original, results.single())
            assertEquals("upload-original", results.single().request.claim.session)
            shadowOf(Looper.getMainLooper()).idle()
            assertTrue(abandoned.isEmpty())
            val second = sourceClaim("9".repeat(32))
            picker.launchSource(second)
            shadowOf(activity.get()).nextStartedActivityForResult
            picker.destroy(true); picker.destroy(true)
            assertEquals(listOf(second), abandoned)
        } finally { picker.destroy(true); activity.pause().stop().destroy() }
    }

    @Test fun sourcePickerRecreationReturnsOriginalWithoutSecondLaunch() {
        val first = Robolectric.buildActivity(PickerActivity::class.java).create().start().resume()
        val original = sourceClaim("a".repeat(32))
        val results = mutableListOf<SharedFoldersSourceClaim>()
        val picker = SharedFoldersActivity.attach(first.get(), null, { _, _ -> fail("Destination result") }, {},
            sourceResult = { _, _ -> fail("Old Activity callback") }, sourceAbandoned = { fail("Recreation is not abandonment") })
        picker.launchSource(original)
        val requestCode = checkNotNull(shadowOf(first.get()).nextStartedActivityForResult).requestCode
        val saved = Bundle()
        picker.save(saved); first.saveInstanceState(saved)
        picker.destroy(false); first.pause().stop().destroy()
        val second = Robolectric.buildActivity(PickerActivity::class.java).create(saved)
        assertTrue(second.get().activityResultRegistry.dispatchResult(requestCode, Activity.RESULT_CANCELED, null))
        val restored = SharedFoldersActivity.attach(second.get(), saved, { _, _ -> fail("Destination result") }, {},
            sourceResult = { request, _ -> results += request }, sourceAbandoned = { fail("Already delivered") })
        try {
            assertSame(original, results.single())
            second.start().resume()
            assertNull(shadowOf(second.get()).nextStartedActivityForResult)
            shadowOf(Looper.getMainLooper()).idle()
            assertEquals(1, results.size)
        } finally { restored.destroy(true); second.pause().stop().destroy() }
    }
}
