package com.smallthingz.centeral.managedsync

import android.app.Application
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

/** Presentation-model checks only; no Compose rendering, picker or approval execution. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, manifest = Config.NONE)
class ManagedReviewDetailsTest {
    @Test fun replacedOrUnavailableOwnerCannotExposeCapturedReviewAsCurrent() {
        val request = request()
        val state = state(request)
        assertTrue(managedReviewIsCurrent(OWNER, state, request))
        assertTrue(managedReviewIsCurrent(OWNER, state.copy(busy = true), request))
        assertFalse(managedReviewIsCurrent(null, state, request))
        assertFalse(managedReviewIsCurrent(OWNER.copy(account = "e".repeat(64)), state, request))
        assertFalse(managedReviewIsCurrent(OWNER.copy(accountGeneration = 2), state, request))
        assertFalse(managedReviewIsCurrent(OWNER.copy(providerGeneration = "e".repeat(64)), state, request))
        assertFalse(managedReviewIsCurrent(OWNER, state.copy(owner = null), request))
        assertFalse(managedReviewIsCurrent(OWNER, state.copy(binding = null), request))
        assertFalse(managedReviewIsCurrent(OWNER, state.copy(binding = BINDING.copy(account = "e".repeat(64))), request))
        assertFalse(managedReviewIsCurrent(OWNER, state.copy(binding = BINDING.copy(accountGeneration = 2)), request))
        assertFalse(managedReviewIsCurrent(OWNER, state.copy(binding = BINDING.copy(providerGeneration = "e".repeat(64))), request))
    }

    @Test fun replacedIntentRevisionOrDuplicateLogicalRequestInvalidatesCapturedReview() {
        val original = request()
        val state = state(original)
        assertFalse(managedReviewIsCurrent(OWNER, state.copy(requests = emptyList()), original))
        assertFalse(managedReviewIsCurrent(OWNER, state.copy(requests = listOf(original, original)), original))
        val changedRevision = request(revision = original.revision + 1)
        assertFalse(managedReviewIsCurrent(OWNER, state.copy(requests = listOf(changedRevision)), original))
        assertTrue(managedReviewIsCurrent(OWNER, state.copy(requests = listOf(changedRevision)), changedRevision))
        val changedIntent = request(name = "Different folder")
        assertFalse(managedReviewIsCurrent(OWNER, state.copy(requests = listOf(changedIntent)), original))
        val terminal = request(status = "declined")
        assertFalse(managedReviewIsCurrent(OWNER, state.copy(requests = listOf(terminal)), terminal))
        val foreign = request(account = "e".repeat(64))
        assertFalse(managedReviewIsCurrent(OWNER, state.copy(requests = listOf(foreign)), foreign))
        assertEquals(listOf(original), state.requests)
        assertNull(state.picker)
    }

    @Test fun fullCapturedIdentityIsInspectableWithoutChangingApprovalInputs() {
        val request = request()
        val state = state(request)
        val before = request.toJson().toString()
        val details = managedReviewDetails(request)
        assertEquals(listOf(
            "Application ID: $APP", "Account: $ACCOUNT", "Folder point: $SET", "Request revision: 7",
            "Resource: sync/$SET/files\nKind: hyperdrive\nPublic key: ${"1".repeat(64)}",
            "Resource: sync/$SET/manifest\nKind: key_value\nPublic key: ${"2".repeat(64)}",
            "Resource: sync/$SET/entries\nKind: append_only_log\nPublic key: ${"3".repeat(64)}",
        ), details)
        assertEquals(before, request.toJson().toString())
        assertEquals(listOf(request), state.requests)
        assertNull(state.picker)
        assertTrue(managedReviewIsCurrent(OWNER, state, request))
    }

    private fun state(request: ManagedSyncRequestRecord) = ManagedFoldersUiState(
        owner = OWNER, binding = BINDING, requests = listOf(request),
    )

    private fun request(account: String = ACCOUNT, name: String = "Extension settings", status: String = "pending", revision: Long = 7): ManagedSyncRequestRecord {
        val bundle = JSONArray()
        listOf("files" to "hyperdrive", "manifest" to "key_value", "entries" to "append_only_log").forEachIndexed { index, (suffix, kind) ->
            bundle.put(JSONObject().put("key", JSONObject().put("app_id", APP).put("resource_id", "sync/$SET/$suffix"))
                .put("display_name", suffix).put("kind", kind).put("public_key", (index + 1).toString().repeat(64))
                .put("metadata", JSONObject().put("centeralsync.set_id", SET).put("centeralsync.alpha", "true").put("centeralsync.name", name)))
        }
        val intent = JSONObject().put("expected_account", account).put("expected_bundle", bundle)
            .put("descriptor", JSONObject().put("kind", "centeral_sync_v1")
                .put("descriptor", JSONObject().put("set_id", SET).put("name", name)))
            .put("suggested_name", "Extension data")
        return ManagedSyncRequestRecord.fromJson(JSONObject().put("app_id", APP)
            .put("operation_id", JSONObject().put("namespace", "b".repeat(32)).put("sequence", 1))
            .put("intent", intent).put("revision", revision).put("status", status)
            .put("attachment_id", JSONObject.NULL).put("selected_mode", JSONObject.NULL))
    }

    companion object {
        private val ACCOUNT = "a".repeat(64)
        private val SET = "c".repeat(32)
        private val APP = "org.example.centeral.native-folder." + "d".repeat(32)
        private val OWNER = ManagedFoldersOwner(ACCOUNT, 1, "f".repeat(64))
        private val BINDING = ManagedNativeBinding(ACCOUNT, 1, OWNER.providerGeneration, "1".repeat(32))
    }
}
