package com.smallthingz.centeral.sharedfolders

import com.smallthingz.centeral.livefolder.*
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

/** Finite parser/correlation cases; synthetic results do not qualify native ownership or SAF I/O. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class SharedFoldersRequesterMapperTest {
    private fun observed(): SafCopyProcessView {
        val owner = SafExportOwner("a".repeat(64), 1, "b".repeat(64), SHARED_FOLDERS_APP, "c".repeat(64), "d".repeat(32))
        return SafCopyProcessView(revision = 3, operationId = owner.nonce, owner = owner, target = null,
            context = null, catalog = null, phase = SafCopyProcessPhase.Opening, admissionOpen = false,
            browseReply = null, directory = null, item = null, pickerRequest = null,
            pickerLaunchClaimed = false, resultSubmitted = false, stagedBytes = null, copyRecovery = null,
            copyJoined = null, sourceSettlement = null, sourceCleanup = null, requesterClosure = null,
            foregroundReleased = false, controllerTasksCompleted = false, stopRequested = false,
            failureClass = null, canDismiss = false, workerOwnershipRetired = false)
    }
    private fun entry(handle: String = "file-1", directory: Boolean = false) = JSONObject()
        .put("handle", handle).put("name", "notes.txt").put("directory", directory)
        .put("size", if (directory) JSONObject.NULL else 7L)
    private fun reply(entries: List<JSONObject>, cursor: String? = null) = FolderRequesterReply(1,
        listOf(JSONObject().put("kind", "entries").put("entries", JSONArray(entries)).put("next_cursor", cursor ?: JSONObject.NULL)))

    @Test fun entriesRemainOpaqueAndPageCursorMustAdvance() {
        val page = reply(listOf(entry(), entry("directory-1", true)), "page-2").sharedFolderPage("page-1")
        assertEquals(listOf("file-1", "directory-1"), (page.entries as SharedFolderListing.Ready<SharedFolderEntry>).entries.map { it.handle })
        assertEquals("page-2", page.nextCursor)
        assertThrows(IllegalArgumentException::class.java) { reply(emptyList(), "page-1").sharedFolderPage("page-1") }
        assertThrows(IllegalArgumentException::class.java) { reply(listOf(entry("../other"))).sharedFolderPage(null) }
    }

    @Test fun malformedAndDuplicateEntriesAreNeverPublishedForSelection() {
        assertThrows(IllegalArgumentException::class.java) { reply(listOf(entry(), entry())).sharedFolderPage(null) }
        assertThrows(IllegalArgumentException::class.java) { reply(List(33) { entry("item-$it") }).sharedFolderPage(null) }
        assertThrows(IllegalArgumentException::class.java) { reply(listOf(entry().put("tree_uri", "content://not-a-remote-entry"))).sharedFolderPage(null) }
        assertThrows(IllegalArgumentException::class.java) { reply(listOf(entry(directory = true).put("size", 4))).sharedFolderPage(null) }
        assertThrows(IllegalArgumentException::class.java) { reply(listOf(entry().put("size", 1.5))).sharedFolderPage(null) }
    }

    @Test fun failedReadIsConcreteAndDoesNotEnableReplay() {
        val result = FolderRequesterReply(3, listOf(JSONObject().put("kind", "failed").put("code", "permission_lost")))
            .sharedFolderPage(null)
        assertEquals(SharedFolderListing.Failed(SharedFolderFailure.PermissionLost, false), result.entries)
        assertNull(result.nextCursor)
    }

    @Test fun allCopySettlementFactsAreRequiredBeforeSaved() {
        val complete = SharedCopyUiEvidence(true, true, true, true, true, true)
        assertTrue(complete.saved)
        for (incomplete in listOf(complete.copy(localOperationSettled = false), complete.copy(sourceCompletionMatches = false),
            complete.copy(destinationClosedAndReadbackMatched = false), complete.copy(actualWorkerJoined = false),
            complete.copy(finishAcknowledged = false), complete.copy(closeAcknowledged = false))) {
            assertFalse(incomplete.saved)
            assertThrows(IllegalArgumentException::class.java) {
                SharedFolderCopy("original", "file", "notes.txt", "Selected document", SharedCopyState.Saved, evidence = incomplete)
            }
        }
    }

    @Test fun retainedBrowseCleanupSurvivesLostAdmissionWithoutOpeningAnotherFolder() {
        val owner = SharedFoldersOwner("account", 1, "device", "provider", "app", "nonce")
        val context = SharedFoldersContext(owner, 3)
        val export = SharedFolderExport("peer", "peer-device", "app", "export", 4, "resource")
        val page = SharedFoldersPage.Browse(SharedFolderRow(export, "Documents", null, "Read-only"),
            SharedFolderDirectory("root", "Documents"), null, SharedFolderListing.Failed(SharedFolderFailure.Io),
            status = SharedFolderBrowseStatus.Uncertain, requesterOperationId = "original")
        val ui = SharedFoldersSnapshot(context, null, page)
        assertTrue(SharedFoldersHostState(ui).hasRetainedWork)
        assertTrue(ui.accepts(SharedFoldersIntent.FinishBrowsingCleanup(context, export, "original")))
        assertFalse(ui.accepts(SharedFoldersIntent.FinishBrowsingCleanup(context, export, "replacement")))
        assertFalse(ui.accepts(SharedFoldersIntent.Back(context, export)))
        assertFalse(ui.accepts(SharedFoldersIntent.ListDirectory(context, export, "root")))
    }

    @Test fun openingCatalogCanBeCancelledAndCompletedStopStillNeedsReconciliation() {
        val opening = observed()
        val waiting = checkNotNull(opening.sharedFolderCatalogWork())
        assertFalse(waiting.closing)
        assertFalse(waiting.needsCleanup)
        val stopped = opening.copy(phase = SafCopyProcessPhase.Stopping, stopRequested = true, controllerTasksCompleted = true)
        val work = checkNotNull(stopped.sharedFolderCatalogWork())
        assertFalse(work.closing)
        assertTrue(work.needsCleanup)
        assertEquals(SharedFolderBrowseStatus.Uncertain, stopped.sharedFolderBrowseStatus(false))
        val activeCleanup = stopped.copy(controllerTasksCompleted = false)
        assertTrue(checkNotNull(activeCleanup.sharedFolderCatalogWork()).closing)
        assertEquals(SharedFolderBrowseStatus.Closing, activeCleanup.sharedFolderBrowseStatus(false))
    }

    @Test fun stoppedDestinationSelectionStillExposesOnlyOriginalCleanup() {
        val base = observed()
        val resource = SafExportResource(SHARED_FOLDERS_APP, "resource", "e".repeat(64))
        val target = FolderRequesterTarget("f".repeat(64), "1".repeat(64), resource, "export", 1)
        val binding = SafCopyBinding(base.owner, target.peerAccount, target.peerDevice, resource, "session", "export", 1, "file", base.operationId)
        val stopped = base.copy(target = target,
            context = FolderRequesterContext(base.owner, target.peerAccount, target.peerDevice, resource, "session", "export", 1),
            phase = SafCopyProcessPhase.Stopping, item = "file", pickerRequest = SafCopyPickerRequest(binding, "application/octet-stream", "notes.txt"),
            stopRequested = true, controllerTasksCompleted = true)
        val copy = checkNotNull(stopped.sharedFolderCopy())
        assertEquals(base.operationId, copy.operationId)
        assertEquals(SharedCopyState.Uncertain, copy.state)
        assertFalse(checkNotNull(copy.evidence).localOperationSettled)
    }

    @Test fun missingNativeClosureOrRetainedWorkerCannotBecomeTerminal() {
        val base = observed().copy(phase = SafCopyProcessPhase.Ended, controllerTasksCompleted = true,
            foregroundReleased = true, canDismiss = true, workerOwnershipRetired = true)
        assertFalse(base.localOperationSettled())
        val noNative = base.copy(requesterClosure = FolderRequesterClosure(true, false, false, false, true, true))
        assertTrue(noNative.localOperationSettled())
        assertFalse(noNative.copy(workerOwnershipRetired = false).localOperationSettled())
        assertFalse(noNative.copy(controllerTasksCompleted = false).localOperationSettled())
        assertFalse(noNative.copy(foregroundReleased = false).localOperationSettled())
    }

    @Test fun unknownColdInventoryAndRetainedDebtCannotBecomeReadyOrSaved() {
        val pending = SafCopyColdInventory(SafCopyColdStatus.Pending, emptyList(), 0)
        assertTrue(pending.admissionBlocked)
        assertEquals("Checking earlier Shared-folder browsing and copies...", pending.sharedFoldersNotice())
        assertNull(pending.sharedFoldersColdRecovery())
        val debt = SafCopyColdInventory(SafCopyColdStatus.Observed,
            listOf(SafCopyColdDebt(SafCopyColdKind.Copy, "a".repeat(32), SafCopyColdReason.Unsettled)), 2)
        assertTrue(debt.admissionBlocked)
        assertNull(debt.sharedFoldersNotice()) // The separate read-only surface does not need a live host.
        val recovery = checkNotNull(debt.sharedFoldersColdRecovery())
        assertFalse(recovery.inventoryFailed)
        assertEquals(listOf(SharedFoldersColdIssue(SafCopyColdKind.Copy, SafCopyColdReason.Unsettled, 1)), recovery.issues)
        assertFalse(recovery.toString().contains("a".repeat(32)))
        val mixed = debt.copy(entries = debt.entries + debt.entries +
            SafCopyColdDebt(SafCopyColdKind.Requester, "b".repeat(32), SafCopyColdReason.UncertainWrite))
        assertEquals(listOf(SharedFoldersColdIssue(SafCopyColdKind.Requester, SafCopyColdReason.UncertainWrite, 1),
            SharedFoldersColdIssue(SafCopyColdKind.Copy, SafCopyColdReason.Unsettled, 2)),
            checkNotNull(mixed.sharedFoldersColdRecovery()).issues)
        assertFalse(checkNotNull(mixed.sharedFoldersColdRecovery()).toString().contains("b".repeat(32)))
        for (reason in SafCopyColdReason.entries) {
            val observed = debt.copy(entries = listOf(SafCopyColdDebt(SafCopyColdKind.Copy, null, reason)))
            assertTrue(observed.admissionBlocked)
            assertEquals(reason, checkNotNull(observed.sharedFoldersColdRecovery()).issues.single().reason)
        }
        val failed = SafCopyColdInventory(SafCopyColdStatus.Failed, emptyList(), 0)
        assertTrue(failed.admissionBlocked)
        assertEquals(SharedFoldersColdRecovery(true, emptyList()), failed.sharedFoldersColdRecovery())
        val historical = SafCopyColdInventory(SafCopyColdStatus.Observed, emptyList(), 3)
        assertFalse(historical.admissionBlocked)
        assertNull(historical.sharedFoldersNotice())
        assertNull(historical.sharedFoldersColdRecovery())
        val privateMessage = "/private/record/${"e".repeat(32)} content://private/document"
        val aggregate = coldStartupFailure(SecurityException(privateMessage))
        val record = coldInspectionDebt(SafCopyColdKind.Requester, "f".repeat(32),
            SafCopyColdScope.Record, SafCopyColdStage.RecordOpen, SecurityException(privateMessage))
        val distinct = checkNotNull(aggregate.copy(entries = aggregate.entries + record + record).sharedFoldersColdRecovery())
        assertTrue(distinct.inventoryFailed)
        assertEquals(2, distinct.issues.size)
        val aggregateIssue = distinct.issues.single { it.diagnostic?.scope == SafCopyColdScope.Inventory }
        val recordIssue = distinct.issues.single { it.diagnostic?.scope == SafCopyColdScope.Record }
        assertEquals(1, aggregateIssue.count)
        assertEquals(2, recordIssue.count)
        assertEquals(SafCopyColdDiagnostic(SafCopyColdScope.Inventory, SafCopyColdStage.Startup, SafCopyColdFailure.SecurityRefused), aggregateIssue.diagnostic)
        assertEquals(SafCopyColdDiagnostic(SafCopyColdScope.Record, SafCopyColdStage.RecordOpen, SafCopyColdFailure.SecurityRefused), recordIssue.diagnostic)
        assertFalse(distinct.toString().contains(privateMessage))
        assertFalse(distinct.toString().contains("f".repeat(32)))
        val unsupported = recordIssue.copy(diagnostic = SafCopyColdDiagnostic(SafCopyColdScope.Record,
            SafCopyColdStage.Schema, SafCopyColdFailure.UnsupportedSchema))
        assertEquals(SafCopyColdFailure.UnsupportedSchema, unsupported.diagnostic?.failure)
        assertFalse(unsupported.toString().contains("legacy", ignoreCase = true))
        val unavailable = aggregateIssue.copy(diagnostic = SafCopyColdDiagnostic(SafCopyColdScope.Inventory,
            SafCopyColdStage.Startup, SafCopyColdFailure.Missing))
        assertEquals(SafCopyColdDiagnostic(SafCopyColdScope.Inventory, SafCopyColdStage.Startup, SafCopyColdFailure.Missing), unavailable.diagnostic)
        for (category in SafCopyColdFailure.entries) {
            val issue = recordIssue.copy(diagnostic = SafCopyColdDiagnostic(SafCopyColdScope.Record, SafCopyColdStage.RecordRead, category))
            assertEquals(SafCopyColdDiagnostic(SafCopyColdScope.Record, SafCopyColdStage.RecordRead, category), issue.diagnostic)
            assertFalse(issue.toString().contains(privateMessage))
            assertFalse(issue.toString().contains("f".repeat(32)))
        }
    }
}
