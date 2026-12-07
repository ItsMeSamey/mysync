package com.smallthingz.centeral.managedsync

import android.app.Application
import android.net.Uri
import com.smallthingz.centeralsync.ManagedPreservedCopies
import kotlin.coroutines.CoroutineContext
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, manifest = Config.NONE)
class ManagedFolderSharingTest {
    @Test fun partialGrantRepairsAllThreeAndPreservesOtherResources() {
        val wire = Wire(shared = 1)
        val access = wire.protocol.load(BINDING, wire.row)
        assertEquals(1, access.count(access.groups.single()))
        val review = wire.protocol.review(access, "group", false)
        wire.protocol.apply(review)
        assertEquals(listOf("share_resources_if_current"), wire.mutations.map { it.getString("operation") })
        val sent = wire.mutations.single()
        assertEquals("group-v1", sent.getString("expected_group_revision"))
        assertEquals(wire.row.request.intent.expectedBundle.map { it.key.resourceId },
            (0 until 3).map { sent.getJSONArray("resources").getJSONObject(it).getString("resource_id") })
        assertEquals(3, sent.getJSONArray("resources").length())
        assertEquals(4, wire.group.getJSONArray("resources").length())
        assertEquals(3, wire.protocol.load(BINDING, wire.row).let { it.count(it.groups.single()) })
    }

    @Test fun receiveOnlyRevocationUsesOneConditionalBundleAndKeepsUnrelatedGrant() {
        val wire = Wire(shared = 3)
        assertEquals(ManagedSyncMode.ReceiveOnly, wire.row.mode)
        val access = wire.protocol.load(BINDING, wire.row)
        wire.protocol.apply(wire.protocol.review(access, "group", true))
        assertEquals("unshare_resources_if_current", wire.mutations.single().getString("operation"))
        assertEquals(1, wire.group.getJSONArray("resources").length())
        assertEquals("other", wire.group.getJSONArray("resources").getJSONObject(0).getString("resource_id"))
    }

    @Test fun recreatedGroupRevisionRejectsSameLookingGroupBeforeMutation() {
        val wire = Wire()
        val review = wire.protocol.review(wire.protocol.load(BINDING, wire.row), "group", false)
        wire.revision = "replacement-group"
        assertThrows(IllegalStateException::class.java) { wire.protocol.apply(review) }
        assertTrue(wire.mutations.isEmpty())
    }

    @Test fun changedRequestRevisionRejectsOriginalReviewBeforeMutation() {
        val wire = Wire()
        val review = wire.protocol.review(wire.protocol.load(BINDING, wire.row), "group", false)
        wire.currentRequest = ManagedSyncRequestRecord.fromJson(wire.row.request.toJson().put("revision", 8))
        assertThrows(IllegalStateException::class.java) { wire.protocol.apply(review) }
        assertTrue(wire.mutations.isEmpty())
    }

    @Test fun changedBundleIdentityRejectsBeforeAnyMutation() {
        val wire = Wire()
        val review = wire.protocol.review(wire.protocol.load(BINDING, wire.row), "group", false)
        wire.resources.getJSONObject(1).put("public_key", "9".repeat(64))
        assertThrows(IllegalStateException::class.java) { wire.protocol.apply(review) }
        assertTrue(wire.mutations.isEmpty())
    }

    @Test fun duplicateResourceOrGroupNeverProjectsAsPrivate() {
        val wire = Wire()
        wire.resources.put(wire.resources.getJSONObject(0))
        assertThrows(IllegalStateException::class.java) { wire.protocol.load(BINDING, wire.row) }
        val other = Wire()
        other.duplicateGroup = true
        assertThrows(IllegalStateException::class.java) { other.protocol.load(BINDING, other.row) }
        assertTrue(wire.mutations.isEmpty())
        assertTrue(other.mutations.isEmpty())
    }

    @Test fun lostAdminCannotConfirmDisplayedReview() {
        val wire = Wire()
        val review = wire.protocol.review(wire.protocol.load(BINDING, wire.row), "group", false)
        wire.group.getJSONArray("members").getJSONObject(0).put("role", "spectator")
        assertThrows(IllegalStateException::class.java) { wire.protocol.apply(review) }
        assertTrue(wire.mutations.isEmpty())
    }

    @Test fun lostReplyConsumesReviewAndReadOnlyRefreshDoesNotReplay() = fixture { f ->
        val review = f.review()
        f.wire.loseReply = true
        assertTrue(f.model.confirmFolderAccess(review))
        assertFalse(f.model.confirmFolderAccess(review))
        f.queue.drain()
        assertEquals(1, f.wire.mutations.size)
        assertNull(f.model.state.value.accessReview)
        assertNull(f.model.state.value.folderAccess)
        assertTrue(f.model.state.value.error!!.contains("not been retried"))
        assertTrue(f.model.reviewFolderAccess(f.wire.row))
        f.queue.drain()
        assertEquals(1, f.wire.mutations.size)
        val loaded = f.model.state.value.folderAccess!!
        assertEquals(3, loaded.count(loaded.groups.single()))
    }

    @Test fun changedAccountGenerationRejectsOldConfirmation() = fixture { f ->
        val review = f.review()
        f.model.bind(OWNER.copy(accountGeneration = 2))
        assertFalse(f.model.confirmFolderAccess(review))
        f.queue.drain()
        assertTrue(f.wire.mutations.isEmpty())
    }

    @Test fun providerReplacementDuringReadCannotPublishOldAccessIntoNewOwner() = fixture { f ->
        assertTrue(f.model.reviewFolderAccess(f.wire.row))
        f.model.bind(OWNER.copy(providerGeneration = "replacement"))
        f.queue.drain()
        assertNull(f.model.state.value.folderAccess)
        assertTrue(f.wire.mutations.isEmpty())
    }

    @Test fun cancelledReviewCannotBeConfirmedAndNeedsNewSnapshot() = fixture { f ->
        val review = f.review()
        f.model.hideFolderAccess()
        assertFalse(f.model.confirmFolderAccess(review))
        assertTrue(f.wire.mutations.isEmpty())
    }

    private class Wire(shared: Int = 0) {
        val row = row()
        var currentRequest = row.request
        var revision = "group-v1"
        val resources = JSONArray().apply { row.request.intent.expectedBundle.forEach { put(it.toJson()) } }
        val group = JSONObject().put("id", "group").put("name", "Family")
            .put("members", JSONArray().put(JSONObject().put("public_key", ACCOUNT).put("role", "admin")))
            .put("resources", JSONArray().put(JSONObject().put("app_id", APP).put("resource_id", "other")).apply {
                row.request.intent.expectedBundle.take(shared).forEach { put(it.key.toJson()) }
            }).put("created_at", 1)
        var duplicateGroup = false
        var loseReply = false
        val mutations = mutableListOf<JSONObject>()
        val protocol = ManagedFolderAccessProtocol { request ->
            fun result(kind: String, data: Any) = JSONObject().put("result", kind).put("data", data)
            when (request.getString("operation")) {
                "get_managed_folder_sync" -> result("managed_folder_sync_operation", currentRequest.toJson())
                "list_resources" -> result("resources", resources)
                "list_groups" -> result("groups", JSONArray().put(group).apply { if (duplicateGroup) put(group) })
                "get_group_access_snapshot" -> result("group_access_snapshot", JSONObject().put("group", group).put("revision", revision))
                "share_resources_if_current", "unshare_resources_if_current" -> {
                    mutations += JSONObject(request.toString())
                    assertEquals(revision, request.getString("expected_group_revision"))
                    val remaining = JSONArray().put(JSONObject().put("app_id", APP).put("resource_id", "other"))
                    if (request.getString("operation") == "share_resources_if_current") row.request.intent.expectedBundle.forEach { remaining.put(it.key.toJson()) }
                    group.put("resources", remaining)
                    revision = "group-v2"
                    if (loseReply) error("lost response after applying")
                    JSONObject().put("result", "applied")
                }
                else -> error("Unexpected SDK operation")
            }
        }
    }
    private class Queue : CoroutineDispatcher() {
        private val actions = java.util.ArrayDeque<Runnable>()
        override fun dispatch(context: CoroutineContext, block: Runnable) { actions.addLast(block) }
        fun drain() { while (actions.isNotEmpty()) actions.removeFirst().run() }
    }
    private class Fixture : AutoCloseable {
        val queue = Queue()
        private val scope = CoroutineScope(SupervisorJob() + queue)
        val wire = Wire()
        private val gateway = object : ManagedFoldersGateway {
            override suspend fun binding(owner: ManagedFoldersOwner) = BINDING
            override suspend fun page(binding: ManagedNativeBinding, after: ManagedPageCursor?) = ManagedFoldersPage(listOf(wire.row), emptyList())
            override suspend fun saved(binding: ManagedNativeBinding) = listOf(wire.row)
            override suspend fun preservedCopies(binding: ManagedNativeBinding, row: ManagedAttachment): ManagedPreservedCopies = error("unused")
            override suspend fun approve(selection: ManagedApprovalSelection, uri: Uri, flags: Int) = error("unused")
            override suspend fun decline(binding: ManagedNativeBinding, request: ManagedSyncRequestRecord) = error("unused")
            override suspend fun act(binding: ManagedNativeBinding, row: ManagedAttachment, action: ManagedFolderAction): String? = error("unused")
            override suspend fun folderAccess(binding: ManagedNativeBinding, row: ManagedAttachment) = wire.protocol.load(binding, row)
            override suspend fun reviewAccess(access: ManagedFolderAccess, groupId: String, revoke: Boolean) = wire.protocol.review(access, groupId, revoke)
            override suspend fun applyAccess(review: ManagedFolderAccessReview) = wire.protocol.apply(review)
        }
        val model = ManagedFoldersUiModel(gateway, scope)
        init { model.bind(OWNER); check(model.refresh()); queue.drain() }
        fun review(): ManagedFolderAccessReview {
            check(model.reviewFolderAccess(wire.row)); queue.drain()
            check(model.reviewGroupAccess(model.state.value.folderAccess!!, "group", false)); queue.drain()
            return model.state.value.accessReview!!
        }
        override fun close() { scope.cancel(); queue.drain() }
    }
    private fun fixture(block: (Fixture) -> Unit) = Fixture().use(block)
    companion object {
        private const val APP = "example.extension"
        private val ACCOUNT = "a".repeat(64)
        private val OWNER = ManagedFoldersOwner(ACCOUNT, 1, "f".repeat(64))
        private val BINDING = ManagedNativeBinding(ACCOUNT, 1, OWNER.providerGeneration, "1".repeat(32))
        private fun row(): ManagedAttachment {
            val set = "c".repeat(32)
            val bundle = JSONArray()
            listOf("files" to "hyperdrive", "manifest" to "key_value", "entries" to "append_only_log").forEachIndexed { index, (suffix, kind) ->
                bundle.put(JSONObject().put("key", JSONObject().put("app_id", APP).put("resource_id", "sync/$set/$suffix"))
                    .put("display_name", suffix).put("kind", kind).put("public_key", (index + 1).toString().repeat(64))
                    .put("metadata", JSONObject().put("centeralsync.set_id", set).put("centeralsync.alpha", "true").put("centeralsync.name", "Extension")))
            }
            val intent = JSONObject().put("expected_account", ACCOUNT).put("expected_bundle", bundle)
                .put("descriptor", JSONObject().put("kind", "centeral_sync_v1").put("descriptor", JSONObject().put("set_id", set).put("name", "Extension")))
                .put("suggested_name", "Extension data")
            val id = "d".repeat(32)
            val request = ManagedSyncRequestRecord.fromJson(JSONObject().put("app_id", APP)
                .put("operation_id", JSONObject().put("namespace", "b".repeat(32)).put("sequence", 1))
                .put("intent", intent).put("revision", 7).put("status", "approved").put("attachment_id", id).put("selected_mode", "receive_only"))
            return ManagedAttachment(id, request, "content://owned.fixture/tree/one", "Extension data", ManagedSyncMode.ReceiveOnly, ManagedLocalPhase.Active, 1)
        }
    }
}
