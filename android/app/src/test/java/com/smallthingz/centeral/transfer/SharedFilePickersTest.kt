package com.smallthingz.centeral.transfer

import android.app.Activity
import android.app.Application
import android.content.ActivityNotFoundException
import android.content.Intent
import android.os.Bundle
import android.os.Looper
import androidx.activity.ComponentActivity
import androidx.activity.result.ActivityResult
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
class SharedFilePickersTest {
    class PickerActivity : ComponentActivity() {
        var pickerAvailable = true

        override fun startActivityForResult(intent: Intent, requestCode: Int, options: Bundle?) {
            if (!pickerAvailable) throw ActivityNotFoundException()
            super.startActivityForResult(intent, requestCode, options)
        }
    }

    @Test
    fun unavailablePickerReleasesItsClaimSoAnotherLaunchCanSucceed() {
        val controller = Robolectric.buildActivity(PickerActivity::class.java).create().start().resume()
        val activity = controller.get()
        val inbox = SharedFileInbox()
        val owner = inbox.createOwner(activity.taskId)
        val delivered = mutableListOf<String>()
        val pickers = SharedFilePickers(activity, owner, { id, _ -> delivered += id }, { _, _ -> fail("Unexpected destination") })
        try {
            val failed = "1".repeat(32)
            activity.pickerAvailable = false
            assertThrows(ActivityNotFoundException::class.java) { pickers.launchSource(sourceIntent(), failed) }
            assertFalse(registeredKeys(activity).contains("centeral.file-picker.${owner.token}.Source.$failed"))
            assertTrue(delivered.isEmpty())

            val retried = "2".repeat(32)
            activity.pickerAvailable = true
            pickers.launchSource(sourceIntent(), retried)
            val request = checkNotNull(shadowOf(activity).nextStartedActivityForResult)
            assertTrue(activity.activityResultRegistry.dispatchResult(request.requestCode, Activity.RESULT_CANCELED, null))
            assertEquals(listOf(retried), delivered)
        } finally {
            pickers.close(finalDestroy = true)
            inbox.finalDestroy(owner)
            controller.pause().stop().destroy()
        }
    }

    @Test
    fun registryDeliversOriginalClaimWithoutAnyFilesComposition() {
        val controller = Robolectric.buildActivity(PickerActivity::class.java).create().start().resume()
        val inbox = SharedFileInbox()
        val owner = inbox.createOwner(controller.get().taskId)
        val received = mutableListOf<Pair<String, ActivityResult>>()
        val pickers = SharedFilePickers(controller.get(), owner, { id, result -> received += id to result }, { _, _ -> fail("Unexpected destination") })
        try {
            val claim = "1".repeat(32)
            pickers.launchSource(sourceIntent(), claim)
            val launched = checkNotNull(shadowOf(controller.get()).nextStartedActivityForResult)
            val returned = Intent().putExtra("owned_result", "source")
            assertTrue(controller.get().activityResultRegistry.dispatchResult(launched.requestCode, Activity.RESULT_OK, returned))
            assertEquals(1, received.size)
            assertEquals(claim, received.single().first)
            assertEquals("source", received.single().second.data?.getStringExtra("owned_result"))
            assertEquals(Activity.RESULT_OK, received.single().second.resultCode)
            shadowOf(Looper.getMainLooper()).idle()
            assertFalse(registeredKeys(controller.get()).contains("centeral.file-picker.${owner.token}.Source.$claim"))
        } finally {
            pickers.close(finalDestroy = true)
            inbox.finalDestroy(owner)
            controller.pause().stop().destroy()
        }
    }

    @Test
    fun recreatedActivityReregistersOriginalDestinationWithoutRelaunch() {
        val first = Robolectric.buildActivity(PickerActivity::class.java).create().start().resume()
        val inbox = SharedFileInbox()
        val owner = inbox.createOwner(first.get().taskId)
        val oldResults = mutableListOf<String>()
        val firstPickers = SharedFilePickers(first.get(), owner, { _, _ -> fail("Unexpected source") }, { id, _ -> oldResults += id })
        val saved = Bundle()
        val claim = "2".repeat(32)
        val requestCode: Int
        try {
            firstPickers.launchDestination(Intent(Intent.ACTION_CREATE_DOCUMENT).setType("application/octet-stream"), claim)
            requestCode = checkNotNull(shadowOf(first.get()).nextStartedActivityForResult).requestCode
            first.saveInstanceState(saved)
        } finally {
            firstPickers.close(finalDestroy = false)
            first.pause().stop().destroy()
        }
        val second = Robolectric.buildActivity(PickerActivity::class.java).create(saved)
        val results = mutableListOf<Pair<String, ActivityResult>>()
        assertTrue(second.get().activityResultRegistry.dispatchResult(requestCode, Activity.RESULT_CANCELED, null))
        assertTrue(results.isEmpty())
        val nextPickers = SharedFilePickers(second.get(), owner, { _, _ -> fail("Unexpected source") }, { id, result -> results += id to result })
        try {
            // register() must deliver the restored result synchronously, before STARTED or a launch.
            assertEquals(listOf(claim), results.map { it.first })
            second.start().resume()
            assertNull(shadowOf(second.get()).nextStartedActivityForResult)
            assertTrue(oldResults.isEmpty())
            assertEquals(listOf(claim), results.map { it.first })
            assertEquals(Activity.RESULT_CANCELED, results.single().second.resultCode)
            assertNull(results.single().second.data)
            shadowOf(Looper.getMainLooper()).idle()
            // Pinned AndroidX 1.13.0 retains launched bookkeeping after queued register delivery.
            // Do not fake a dispatch or mutate Registry state merely to report cleanup.
            assertTrue(registeredKeys(second.get()).contains("centeral.file-picker.${owner.token}.Destination.$claim"))
            assertEquals(1, results.size)
        } finally {
            nextPickers.close(finalDestroy = true)
            inbox.finalDestroy(owner)
            second.pause().stop().destroy()
        }
    }

    @Test
    fun cancelledInboxClaimCannotOverwriteUndeliveredPickerOrConsumeNewClaim() {
        val controller = Robolectric.buildActivity(PickerActivity::class.java).create().start().resume()
        val inbox = SharedFileInbox()
        val owner = inbox.createOwner(controller.get().taskId)
        val transferOwner = TransferOwner("a".repeat(64), 7L, "b".repeat(64))
        val binding = org.json.JSONObject().put("account", transferOwner.accountId)
            .put("generation", transferOwner.accountGeneration).put("provider", transferOwner.providerGeneration).toString()
        val delivered = mutableListOf<String>()
        val pickers = SharedFilePickers(controller.get(), owner, { id, _ ->
            delivered += id
            // A stale callback may attempt cleanup, but cannot consume a different current claim.
            runCatching { inbox.consumePicker(owner, id) }.onSuccess { inbox.complete(owner, id) }
        }, { _, _ -> fail("Unexpected destination") })
        try {
            val original = inbox.claimPicker(owner, SharePickerKind.Source, binding, transferOwner)
            pickers.launchSource(sourceIntent(), original)
            val oldRequest = checkNotNull(shadowOf(controller.get()).nextStartedActivityForResult).requestCode
            assertTrue(inbox.cancel(owner, original))
            val next = inbox.claimPicker(owner, SharePickerKind.Source, binding, transferOwner)
            assertThrows(IllegalStateException::class.java) { pickers.launchSource(sourceIntent(), next) }
            assertNull(shadowOf(controller.get()).nextStartedActivityForResult)
            assertTrue(controller.get().activityResultRegistry.dispatchResult(oldRequest, Activity.RESULT_CANCELED, null))
            assertEquals(next, inbox.snapshot(owner).slot?.id)
            assertEquals(SharedFilePhase.Pending, inbox.snapshot(owner).slot?.phase)
            pickers.launchSource(sourceIntent(), next)
            val nextRequest = checkNotNull(shadowOf(controller.get()).nextStartedActivityForResult).requestCode
            assertNotEquals(oldRequest, nextRequest)
            controller.get().activityResultRegistry.dispatchResult(oldRequest, Activity.RESULT_OK, Intent())
            assertEquals(listOf(original), delivered)
            assertEquals(next, inbox.snapshot(owner).slot?.id)
            assertTrue(controller.get().activityResultRegistry.dispatchResult(nextRequest, Activity.RESULT_CANCELED, null))
            assertEquals(listOf(original, next), delivered)
            assertNull(inbox.snapshot(owner).slot)
        } finally {
            pickers.close(finalDestroy = true)
            inbox.finalDestroy(owner)
            controller.pause().stop().destroy()
        }
    }

    private fun registeredKeys(activity: ComponentActivity): List<String> {
        val state = Bundle()
        activity.activityResultRegistry.onSaveInstanceState(state)
        return state.getStringArrayList("KEY_COMPONENT_ACTIVITY_REGISTERED_KEYS").orEmpty()
    }

    private fun sourceIntent() = Intent(Intent.ACTION_OPEN_DOCUMENT).setType("application/octet-stream")
}
