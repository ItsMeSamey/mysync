package com.smallthingz.centeral

import android.app.Application
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
class GroupPermissionModelTest {
    private val local = "a".repeat(64)
    private val other = "b".repeat(64)
    private val third = "c".repeat(64)
    private val resource = PermissionResourceKey("browser.example", "extension/settings")

    private fun snapshot(): JSONObject = JSONObject().apply {
        put("local_public_key", local)
        put("groups", JSONArray().put(JSONObject().apply {
            put("id", "group-1"); put("name", "Family")
            put("members", JSONArray().put(member(local, "admin")).put(member(other, "spectator")))
            put("resources", JSONArray().put(key(resource)))
        }))
        put("people", JSONArray().put(JSONObject().apply {
            put("public_key", other); put("display_name", "Robin"); put("status", "connected")
        }).put(JSONObject().apply {
            put("public_key", third); put("display_name", "Jamie"); put("status", "connected")
        }))
        put("resources", JSONArray().put(JSONObject().apply {
            put("key", key(resource)); put("display_name", "Extension settings"); put("kind", "key_value"); put("public_key", "1".repeat(64))
        }))
    }

    private fun member(account: String, role: String) = JSONObject().put("public_key", account).put("role", role)
    private fun key(value: PermissionResourceKey) = JSONObject().put("app_id", value.appId).put("resource_id", value.resourceId)
    private fun group(snapshot: JSONObject) = requireNotNull(snapshot.permissionGroup("group-1"))
    private fun rawGroup(snapshot: JSONObject) = snapshot.getJSONArray("groups").getJSONObject(0)

    @Test fun changedGroupScopeOrLostAdminBlocksReviewedChange() {
        val original = snapshot()
        val command = GroupPermissionCommand(local, group(original), PermissionChange.SetRole(other, PermissionRole.ReadWrite))
        assertNull(command.validationError(original))
        val expanded = JSONObject(original.toString())
        rawGroup(expanded).getJSONArray("resources").put(key(PermissionResourceKey("mail.example", "preferences")))
        assertNotNull(command.validationError(expanded))
        val demoted = JSONObject(original.toString())
        rawGroup(demoted).getJSONArray("members").getJSONObject(0).put("role", "member")
        assertNotNull(command.validationError(demoted))
        val replacedAccount = JSONObject(original.toString()).put("local_public_key", third)
        assertNotNull(command.validationError(replacedAccount))
    }

    @Test fun duplicateCaseEquivalentMembersCannotAuthorizeMutation() {
        val original = snapshot()
        rawGroup(original).getJSONArray("members").put(member(local.uppercase(), "admin"))
        assertNull(original.permissionGroup("group-1"))
    }

    @Test fun reorderedSnapshotPreservesExactReviewButChangedRoleDoesNot() {
        val original = snapshot()
        val command = GroupPermissionCommand(local, group(original), PermissionChange.RemovePerson(other))
        val reordered = JSONObject(original.toString())
        rawGroup(reordered).put("members", JSONArray().put(member(other, "spectator")).put(member(local, "admin")))
        assertNull(command.validationError(reordered))
        rawGroup(reordered).getJSONArray("members").getJSONObject(0).put("role", "member")
        assertNotNull(command.validationError(reordered))
    }

    @Test fun roleAndMembershipEditsCannotRemoveOwnAdminAndRequireConnectedInvitee() {
        val original = snapshot()
        assertNotNull(GroupPermissionCommand(local, group(original), PermissionChange.SetRole(local, PermissionRole.ReadOnly)).validationError(original))
        assertNotNull(GroupPermissionCommand(local, group(original), PermissionChange.RemovePerson(local)).validationError(original))
        val addition = GroupPermissionCommand(local, group(original), PermissionChange.AddPerson(third, PermissionRole.ReadOnly))
        assertNull(addition.validationError(original))
        original.getJSONArray("people").getJSONObject(1).put("status", "pending_incoming")
        assertNotNull(addition.validationError(original))
    }

    @Test fun resourceCommandUsesExactOwningAppAndCanRemoveStaleGrantWithoutDeletingData() {
        val original = snapshot()
        original.put("resources", JSONArray())
        val unshare = GroupPermissionCommand(local, group(original), PermissionChange.ShareResource(resource, false))
        assertNull(unshare.validationError(original))
        assertEquals("browser.example", unshare.appId("provider.example"))
        val request = unshare.request()
        assertEquals("unshare_resource", request.getString("operation"))
        assertEquals("extension/settings", request.getString("resource_id"))
        assertEquals("group-1", request.getString("group_id"))
        assertFalse(request.has("delete_data"))
        val newResource = PermissionResourceKey("browser.example", "missing")
        assertNotNull(GroupPermissionCommand(local, group(original), PermissionChange.ShareResource(newResource, true)).validationError(original))
    }

    @Test fun sharingReviewRejectsSameKeyResourceReplacement() {
        val original = snapshot()
        rawGroup(original).put("resources", JSONArray())
        val reviewed = original.permissionResources().single()
        val command = GroupPermissionCommand(local, group(original), PermissionChange.ShareResource(resource, true, reviewed))
        assertNull(command.validationError(original))
        original.getJSONArray("resources").getJSONObject(0).put("public_key", "2".repeat(64))
        assertNotNull(command.validationError(original))
        original.getJSONArray("resources").getJSONObject(0).put("public_key", "1".repeat(64)).put("kind", "hyperdrive")
        assertNotNull(command.validationError(original))
    }

    @Test fun resourceRequestsBindReviewedIdentityAndKeepExplicitUnavailableCleanup() {
        val original = snapshot()
        val reviewed = original.permissionResources().single()
        val unshare = GroupPermissionCommand(local, group(original), PermissionChange.ShareResource(resource, false, reviewed))
        assertNull(unshare.validationError(original))
        assertEquals("unshare_resource_if_current", unshare.request().getString("operation"))
        assertEquals(reviewed.publicKey, unshare.request().getString("expected_public_key"))
        val replacement = JSONObject(original.toString())
        replacement.getJSONArray("resources").getJSONObject(0).put("public_key", "2".repeat(64))
        assertNotNull(unshare.validationError(replacement))
        val missing = JSONObject(original.toString()).put("resources", JSONArray())
        assertNotNull(unshare.validationError(missing))
        val cleanup = GroupPermissionCommand(local, group(missing), PermissionChange.ShareResource(resource, false))
        assertNull(cleanup.validationError(missing))
        assertEquals("unshare_resource", cleanup.request().getString("operation"))
        assertFalse(cleanup.request().has("expected_public_key"))
        rawGroup(original).put("resources", JSONArray())
        val share = GroupPermissionCommand(local, group(original), PermissionChange.ShareResource(resource, true, reviewed))
        assertNull(share.validationError(original))
        assertEquals("share_resource_if_current", share.request().getString("operation"))
        assertEquals(reviewed.publicKey, share.request().getString("expected_public_key"))
    }

    @Test fun acceptedSubmissionCannotDuplicateOrDismissAndFastCompletionNeedsNewRevision() {
        val original = snapshot()
        val controller = GroupPermissionReviewController(local, 7)
        assertTrue(controller.open(group(original), PermissionChange.SetRole(other, PermissionRole.ReadWrite)))
        val expected = requireNotNull(controller.snapshot())
        var submissions = 0
        assertTrue(controller.confirm(expected, original, local, 7, 10, true) { submissions++; true })
        val submitting = requireNotNull(controller.snapshot())
        assertFalse(controller.confirm(submitting, original, local, 7, 10, true) { submissions++; true })
        assertFalse(controller.dismiss(submitting))
        controller.observe(local, 7, 10, false, null)
        assertNotNull(controller.snapshot())
        controller.observe(local, 7, 12, false, null)
        assertNull(controller.snapshot())
        assertEquals(1, submissions)
    }

    @Test fun errorCanBeReviewedAgainButStaleGenerationNeverDispatches() {
        val original = snapshot()
        val controller = GroupPermissionReviewController(local, 7)
        controller.open(group(original), PermissionChange.SetRole(other, PermissionRole.ReadWrite))
        val expected = requireNotNull(controller.snapshot())
        controller.confirm(expected, original, local, 7, 10, true) { true }
        controller.observe(local, 7, 12, false, "Provider unavailable")
        val failed = requireNotNull(controller.snapshot())
        assertNull(failed.submittedAtRevision)
        assertEquals("Provider unavailable", failed.error)
        var sent = false
        assertFalse(controller.confirm(failed, original, local, 8, 12, true) { sent = true; true })
        assertFalse(sent)
        assertNull(controller.snapshot())
    }

    @Test fun unconfirmedCreationCannotBeRetriedOrEditedAfterPotentiallyCommittedRequest() {
        val controller = GroupCreationController(local, 7)
        controller.edit("Family")
        var submissions = 0
        assertTrue(controller.submit(controller.snapshot(), local, 7, 20, true) { submissions++; true })
        controller.observe(local, 7, 20, false, null)
        assertFalse(controller.snapshot().completed)
        controller.observe(local, 7, 22, false, "Reply lost after sending")
        val uncertain = controller.snapshot()
        assertTrue(uncertain.outcomeUncertain)
        assertFalse(uncertain.editable)
        controller.edit("Another group")
        assertEquals("Family", controller.snapshot().name)
        assertFalse(controller.submit(controller.snapshot(), local, 7, 22, true) { submissions++; true })
        assertEquals(1, submissions)
        assertFalse(controller.snapshot().completed)
    }

    @Test fun rejectedBeforeCreationDispatchCanRetryButReplacementOwnerCannot() {
        val controller = GroupCreationController(local, 7)
        controller.edit("Family")
        assertFalse(controller.submit(controller.snapshot(), local, 7, 20, true) { false })
        assertTrue(controller.snapshot().editable)
        assertFalse(controller.snapshot().outcomeUncertain)
        var acceptedSubmissions = 0
        assertTrue(controller.submit(controller.snapshot(), local, 7, 20, true) { acceptedSubmissions++; true })
        assertEquals(1, acceptedSubmissions)
        val replaced = GroupCreationController(local, 7)
        replaced.edit("Family")
        var sent = false
        assertFalse(replaced.submit(replaced.snapshot(), local, 8, 20, true) { sent = true; true })
        assertFalse(sent)
    }
}
