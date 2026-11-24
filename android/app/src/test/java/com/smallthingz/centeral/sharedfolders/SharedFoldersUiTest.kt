package com.smallthingz.centeral.sharedfolders

import org.junit.Assert.*
import org.junit.Test
import com.smallthingz.centeral.livefolder.*

class SharedFoldersUiTest {
    private val owner = SharedFoldersOwner("a".repeat(64), 3, "b".repeat(64), "provider-7", "centeral", "runtime-original")
    private val context = SharedFoldersContext(owner, 12)
    private val export = SharedFolderExport("c".repeat(64), "d".repeat(64), "centeral", "export-1", 4, "resource-binding-1")
    private val row = SharedFolderRow(export, "Reference documents", "Mira's laptop", "Shared with Research", browseAllowed = true)
    private fun overview() = SharedFoldersSnapshot(context, owner, SharedFoldersPage.Overview(
        SharedFolderListing.Ready(listOf(row.copy(ownerState = SharedFolderOwnerState.Sharing))),
        SharedFolderListing.Ready(listOf(row))), SharedFoldersAvailability.Ready, SharedFoldersCapability.entries.toSet())
    private fun browse() = overview().copy(page = SharedFoldersPage.Browse(row, SharedFolderDirectory("root", "Reference documents"), null,
        SharedFolderListing.Ready(listOf(SharedFolderEntry("file-1", "notes.txt", false, 12), SharedFolderEntry("dir-1", "Archive", true)))))

    @Test fun unavailableAndStaleCallbacksCannotAdmitNewWork() {
        val original = overview()
        val action = SharedFoldersIntent.Browse(context, export)
        assertTrue(original.accepts(action))
        assertFalse(original.copy(availability = SharedFoldersAvailability.Unavailable).accepts(action))
        assertFalse(original.copy(currentOwner = owner.copy(accountGeneration = 4)).accepts(action))
        assertFalse(original.copy(context = context.copy(revision = 13)).accepts(action))
        assertFalse(original.accepts(action.copy(export = export.copy(resourceBinding = "other-resource"))))
        assertFalse(original.accepts(action.copy(export = export.copy(exportRevision = 5))))
        assertFalse(original.accepts(action.copy(export = export.copy(appId = "other-app"))))
        val owned = row.copy(ownerState = SharedFolderOwnerState.Sharing, manageAccessAllowed = true)
        val manage = SharedFoldersIntent.ManageAccess(context, export)
        val listing = original.copy(page = SharedFoldersPage.Overview(SharedFolderListing.Ready(listOf(owned)), SharedFolderListing.Ready(emptyList())))
        assertTrue(listing.accepts(manage))
        assertFalse(listing.copy(capabilities = listing.capabilities - SharedFoldersCapability.ManageAccess).accepts(manage))
        val preview = SharedFolderPolicyPreviewUi("exact-preview", true, emptyList(), false)
        val access = SharedFoldersPage.Access(owned, 4, emptyList(), preview, false, true, true, false)
        val editor = original.copy(page = access)
        val apply = SharedFoldersIntent.ApplyPolicy(context, export, 4)
        assertTrue(editor.accepts(apply))
        assertFalse(editor.accepts(apply.copy(policyRevision = 3)))
        assertFalse(editor.accepts(apply.copy(export = export.copy(exportRevision = 5))))
        assertFalse(editor.copy(page = access.copy(canApply = false)).accepts(apply))
        assertFalse(editor.copy(page = access.copy(current = false)).accepts(apply))
        assertTrue(editor.copy(currentOwner = null, page = access.copy(busy = true)).accepts(SharedFoldersIntent.ClosePolicy(context, export)))
        val account = FolderPolicyAccount(owner.accountId, null, null, true)
        val staleRule = FolderPolicyGrant(FolderPolicyPrincipal.Group("former-group"), FolderPolicyRights(true, true))
        val originalPolicy = FolderPolicy(FolderPolicyRights(false, false), listOf(staleRule))
        val choices = policyEditorChoices(originalPolicy, listOf(account), emptyList(), emptyMap())
        val untouched = editedFolderPolicy(originalPolicy, choices)
        assertEquals(originalPolicy.ceiling, untouched.ceiling)
        assertEquals(originalPolicy.grants, untouched.grants)
        assertTrue(choices.single { it.accountId == "group:former-group" }.unavailable)
        val changedChoices = choices.map { if (it.accountId == owner.accountId) it.copy(read = true) else it }
        val changedPolicy = editedFolderPolicy(originalPolicy, changedChoices)
        assertFalse(changedPolicy.ceiling.read) // Adding a rule must not silently enable a NoAccess ceiling.
        assertEquals(staleRule, changedPolicy.grants.single { it.principal == staleRule.principal })
        val removed = editedFolderPolicy(originalPolicy, choices.map { if (it.accountId == "group:former-group") it.copy(read = false, edited = true) else it })
        assertTrue(removed.grants.isEmpty())
        val absent = editedFolderPolicy(null, policyEditorChoices(null, listOf(account), emptyList(), emptyMap()))
        assertFalse(absent.ceiling.read);assertTrue(absent.grants.isEmpty())
        val hiddenCeiling = FolderPolicy(FolderPolicyRights(true, true), listOf(staleRule))
        val preserved = editedFolderPolicy(hiddenCeiling, policyEditorChoices(hiddenCeiling, listOf(account), emptyList(), mapOf(owner.accountId to true)))
        assertTrue(preserved.ceiling.write);assertEquals(staleRule, preserved.grants.first())
        val explicitDeny = FolderPolicyGrant(FolderPolicyPrincipal.Account(owner.accountId), FolderPolicyRights(false, false))
        val deniedPolicy = FolderPolicy(FolderPolicyRights(true, false), listOf(explicitDeny, staleRule))
        val denyChoices = policyEditorChoices(deniedPolicy, listOf(account), emptyList(), mapOf(POLICY_READ_CEILING to false))
        assertEquals(deniedPolicy.grants, editedFolderPolicy(deniedPolicy, denyChoices).grants)
    }

    @Test fun pickingIsNotStartingAndOriginalDraftCancellationSurvivesAccountChange() {
        val pick = SharedFoldersIntent.SelectFolder(context)
        assertTrue(overview().accepts(pick))
        assertFalse(overview().accepts(SharedFoldersIntent.Start(context, "draft-1")))
        val draft = SharedFoldersPage.Review("draft-1", "Photos", "content://local-only/tree/selected", emptyList())
        val review = overview().copy(page = draft)
        assertFalse(review.accepts(SharedFoldersIntent.Start(context, draft.draftId)))
        val recipientStep = draft.copy(stage = SharedFolderReviewStage.Recipients, canReview = true,
            groups = listOf(SharedFolderGroupChoice("family", "Family", "revision-original", emptyList())))
        val choosing = review.copy(page = recipientStep)
        assertTrue(choosing.accepts(SharedFoldersIntent.SelectRecipient(context, draft.draftId, null)))
        assertTrue(choosing.accepts(SharedFoldersIntent.SelectRecipient(context, draft.draftId, "family")))
        assertFalse(choosing.accepts(SharedFoldersIntent.SelectRecipient(context, draft.draftId, "unknown")))
        assertTrue(choosing.accepts(SharedFoldersIntent.ReviewRecipients(context, draft.draftId)))
        assertFalse(choosing.copy(page = recipientStep.copy(busy = true)).accepts(SharedFoldersIntent.ReviewRecipients(context, draft.draftId)))
        assertFalse(choosing.accepts(SharedFoldersIntent.Start(context, draft.draftId)))
        // Own-device-only approval can have no group members; the original opaque review remains required.
        val ready = review.copy(page = draft.copy(recipients = emptyList(), canStart = true))
        assertTrue(ready.accepts(SharedFoldersIntent.Start(context, draft.draftId)))
        // Policy presentation never treats group membership as effective access or stale review as approval.
        val excluded = SharedFolderPolicyAccountUi("e".repeat(64), "Research member", true, false, false, false, listOf("Research"))
        assertEquals("Requested: Read", sharedPolicyRequestedLabel(excluded))
        assertEquals("Effective access: No access", sharedPolicyEffectiveLabel(excluded))
        val policy = SharedFolderPolicyPreviewUi("original-preview", false, listOf(excluded), false)
        val changed = ready.copy(page = draft.copy(canStart = true, policyPreview = policy))
        assertFalse(changed.accepts(SharedFoldersIntent.Start(context, draft.draftId)))
        assertTrue(changed.accepts(SharedFoldersIntent.CancelDraft(context, draft.draftId)))
        assertTrue(changed.copy(page = draft.copy(canStart = true, policyPreview = policy.copy(current = true)))
            .accepts(SharedFoldersIntent.Start(context, draft.draftId)))
        assertFalse(ready.accepts(SharedFoldersIntent.Start(context, "draft-2")))
        assertTrue(ready.copy(currentOwner = null).accepts(SharedFoldersIntent.CancelDraft(context, draft.draftId)))
        assertTrue(ready.copy(page = (ready.page as SharedFoldersPage.Review).copy(starting = true, busy = true))
            .accepts(SharedFoldersIntent.CancelDraft(context, draft.draftId)))
        assertFalse(ready.copy(page = (ready.page as SharedFoldersPage.Review).copy(starting = true, canCancel = false)).accepts(SharedFoldersIntent.CancelDraft(context, draft.draftId)))
    }

    @Test fun fileAndPageActionsRemainBoundToExactExportDirectoryAndCursor() {
        val current = browse()
        val copy = SharedFoldersIntent.ChooseCopyDestination(context, export, "root", "file-1")
        assertTrue(current.accepts(copy))
        assertFalse(current.accepts(copy.copy(file = "dir-1")))
        assertFalse(current.accepts(copy.copy(directory = "old-directory")))
        assertFalse(current.accepts(copy.copy(export = export.copy(deviceId = "other-device"))))
        assertTrue(current.accepts(SharedFoldersIntent.ListDirectory(context, export, "dir-1")))
        assertFalse(current.accepts(SharedFoldersIntent.ListDirectory(context, export, "unlisted")))
        val page = (current.page as SharedFoldersPage.Browse).copy(nextCursor = "cursor-2")
        assertTrue(current.copy(page = page).accepts(SharedFoldersIntent.ListDirectory(context, export, "root", "cursor-2")))
        assertFalse(current.copy(page = page).accepts(SharedFoldersIntent.ListDirectory(context, export, "root", "cursor-1")))
        val inaccessible = current.copy(page = page.copy(share = page.share.copy(unavailableReason = SharedFolderFailure.PermissionLost)))
        assertFalse(inaccessible.accepts(copy))
        assertFalse(inaccessible.accepts(SharedFoldersIntent.ListDirectory(context, export, "root")))
        assertFalse(current.copy(page = page.copy(entries = SharedFolderListing.Failed(SharedFolderFailure.Unavailable, true)))
            .accepts(SharedFoldersIntent.ListDirectory(context, export, "root", "cursor-2")))
    }

    @Test fun copyCompletionRequiresTypedReadbackAndLocalSettlementEvidence() {
        assertThrows(IllegalArgumentException::class.java) {
            SharedFolderCopy("copy-1", "file-1", "notes.txt", "Downloads", SharedCopyState.Saved)
        }
        assertThrows(IllegalArgumentException::class.java) {
            SharedFolderCopy("copy-1", "file-1", "notes.txt", "Downloads", SharedCopyState.Saved,
                evidence = SharedCopyUiEvidence(false, true, true, true, true, true))
        }
        val copy = SharedFolderCopy("copy-1", "file-1", "notes.txt", "Downloads", SharedCopyState.Saved,
            evidence = SharedCopyUiEvidence(true, true, true, true, true, true))
        val page = (browse().page as SharedFoldersPage.Browse).copy(copy = copy)
        val state = browse().copy(page = page)
        assertTrue(state.accepts(SharedFoldersIntent.DismissCopy(context, export, "copy-1")))
        assertFalse(state.accepts(SharedFoldersIntent.ChooseCopyDestination(context, export, "root", "file-1")))
    }

    @Test fun uncertainCopyCannotReplayAndCleanupCannotDisappearEarly() {
        val base = browse(); val page = base.page as SharedFoldersPage.Browse
        val copy = SharedFolderCopy("copy-1", "file-1", "notes.txt", "Downloads", SharedCopyState.Uncertain)
        val uncertain = base.copy(page = page.copy(copy = copy), currentOwner = null)
        assertTrue(uncertain.accepts(SharedFoldersIntent.ReconcileCopy(context, export, "copy-1")))
        assertFalse(uncertain.accepts(SharedFoldersIntent.ReconcileCopy(context, export, "replacement")))
        assertFalse(uncertain.accepts(SharedFoldersIntent.ChooseCopyDestination(context, export, "root", "file-1")))
        assertFalse(uncertain.accepts(SharedFoldersIntent.Back(context, export)))
        assertFalse(uncertain.accepts(SharedFoldersIntent.ListDirectory(context, export, "root")))
        for (state in listOf(SharedCopyState.Cancelling, SharedCopyState.IoPending, SharedCopyState.ProviderPending)) {
            assertFalse(base.copy(page = page.copy(copy = copy.copy(state = state))).accepts(SharedFoldersIntent.DismissCopy(context, export, "copy-1")))
            assertFalse(base.copy(page = page.copy(copy = copy.copy(state = state))).accepts(SharedFoldersIntent.Back(context, export)))
        }
    }

    @Test fun stoppingPreservesOwnerAndCannotBeRepeatedAsAnotherExport() {
        val stop = SharedFoldersIntent.Stop(context, export)
        assertTrue(overview().copy(currentOwner = null).accepts(stop))
        assertFalse(overview().accepts(stop.copy(export = export.copy(exportId = "other"))))
        for (state in listOf(SharedFolderOwnerState.StopRequested, SharedFolderOwnerState.IoPending,
            SharedFolderOwnerState.ProviderPending, SharedFolderOwnerState.Stopped)) {
            val page = (overview().page as SharedFoldersPage.Overview).copy(own = SharedFolderListing.Ready(listOf(row.copy(ownerState = state))))
            assertFalse(overview().copy(page = page).accepts(stop))
        }
    }

    @Test fun loadingAndPermissionFailureNeverAdmitAnAutomaticRetry() {
        val state = browse(); val page = state.page as SharedFoldersPage.Browse
        val refresh = SharedFoldersIntent.ListDirectory(context, export, "root")
        assertFalse(state.copy(page = page.copy(entries = SharedFolderListing.Loading)).accepts(refresh))
        assertFalse(state.copy(page = page.copy(entries = SharedFolderListing.Failed(SharedFolderFailure.PermissionLost))).accepts(refresh))
        assertTrue(state.copy(page = page.copy(entries = SharedFolderListing.Failed(SharedFolderFailure.Unavailable, retryAllowed = true))).accepts(refresh))
        assertTrue(state.copy(page = page.copy(entries = SharedFolderListing.Ready(emptyList()))).accepts(refresh))
    }
}
