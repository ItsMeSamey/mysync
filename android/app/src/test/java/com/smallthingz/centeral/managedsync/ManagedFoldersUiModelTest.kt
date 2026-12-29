package com.smallthingz.centeral.managedsync

import com.smallthingz.centeralsync.ManagedFolderRunProgress

import android.view.View
import android.view.ViewGroup
import androidx.core.view.children
import smallthingz.ui.geometry.Offset
import smallthingz.ui.geometry.Rect
import smallthingz.ui.graphics.toArgb
import smallthingz.ui.text.view.ParagraphView
import smallthingz.ui.unit.IntSize
import android.app.Application
import android.net.Uri
import com.smallthingz.centeralsync.ManagedFolderEngineBinding
import com.smallthingz.centeralsync.ManagedPreservedCopies
import com.smallthingz.centeralsync.ManagedPreservedCopy
import com.smallthingz.centeralsync.SyncMode
import java.util.ArrayDeque
import kotlin.coroutines.CoroutineContext
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Deferred
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.MutableStateFlow
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

/** Real retained model/coroutines; only Provider/SAF boundary is fake. No clocks, sleeps or native calls. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, manifest = Config.NONE)
class ManagedFoldersUiModelTest {
    @Test fun failedPeerInventoryIsNotAConfirmedEmptyList() = fixture { f ->
        val active = activeRow()
        f.gateway.rows = listOf(active); f.gateway.first = emptyList()
        assertTrue(f.model.refresh()); f.queue.drain()
        f.gateway.failPeerInventory = true
        assertTrue(f.model.showPeerReports(active)); f.queue.drain()
        val failed = checkNotNull(f.model.state.value.peerReview)
        assertFalse(failed.loading)
        assertFalse(failed.inventoryResolved)
        assertTrue(failed.candidates.isEmpty())
        assertNotNull(failed.error)
        f.gateway.failPeerInventory = false
        f.gateway.peerCandidates = emptyList()
        assertTrue(f.model.refreshPeerDevices()); f.queue.drain()
        val empty = checkNotNull(f.model.state.value.peerReview)
        assertFalse(empty.loading)
        assertTrue(empty.inventoryResolved)
        assertTrue(empty.candidates.isEmpty())
        assertNull(empty.error)
        assertEquals(0, f.gateway.peerChecks.size)
    }

    @Test fun explicitlyCheckedPeerReportsStayWithExactTargets() = fixture { f ->
        val active = activeRow()
        val second = PEER.copy(deviceId = "b".repeat(64))
        f.gateway.rows = listOf(active); f.gateway.first = emptyList()
        f.gateway.peerCandidates = listOf(ManagedPeerCandidate(PEER, "Work laptop", false), ManagedPeerCandidate(second, "Home laptop", false))
        assertTrue(f.model.refresh()); f.queue.drain()
        assertTrue(f.model.showPeerReports(active)); f.queue.drain()
        assertTrue(f.model.state.value.peerReview!!.lastReports.isEmpty())
        assertTrue(f.model.selectPeer(PEER)); assertTrue(f.model.checkPeer()); f.queue.drain()
        f.gateway.peerChecks.single().finish(ManagedPeerStatus.ReportedRunning); f.queue.drain()
        val firstResult = checkNotNull(f.model.state.value.peerReview!!.lastReports[PEER])
        assertEquals(ManagedPeerStatus.ReportedRunning, firstResult.status)
        assertTrue(f.model.selectPeer(second)); assertTrue(f.model.checkPeer()); f.queue.drain()
        f.gateway.peerChecks.last().finish(ManagedPeerStatus.ReportedCompleted); f.queue.drain()
        assertTrue(f.model.selectPeer(PEER))
        val overview = f.model.state.value.peerReview!!.lastReports
        assertEquals(firstResult, overview[PEER])
        assertEquals(ManagedPeerStatus.ReportedCompleted, overview[second]?.status)
        assertEquals(2, f.gateway.peerChecks.size)
        val replacement = f.gateway.peerCandidates.first().let { it.copy(target = it.target.copy(generation = it.target.generation + 1)) }
        f.gateway.peerCandidates = listOf(replacement, f.gateway.peerCandidates.last())
        assertTrue(f.model.refreshPeerDevices()); f.queue.drain()
        assertEquals(setOf(second), f.model.state.value.peerReview!!.lastReports.keys)
        assertNull(f.model.state.value.peerReview!!.selected)
        assertEquals(2, f.gateway.peerChecks.size)
        f.model.bind(OWNER.copy(accountGeneration = OWNER.accountGeneration + 1)); f.queue.drain()
        assertNull(f.model.state.value.peerReview)
    }

    @Test fun deviceReportNeverGatesFolderActionsOrOverwritesTheirIndependentResult() = fixture { f ->
        val active = activeRow()
        f.gateway.rows = listOf(active); f.gateway.first = emptyList()
        assertTrue(f.model.refresh()); f.queue.drain()
        for ((index, action) in listOf(ManagedFolderAction.Sync, ManagedFolderAction.Pause).withIndex()) {
            assertTrue(f.model.showPeerReports(active)); f.queue.drain()
            assertNull(f.model.state.value.peerReview!!.selected)
            assertTrue(f.model.selectPeer(PEER))
            assertTrue(f.model.checkPeer()); f.queue.drain()
            val original = f.gateway.peerChecks.last()
            assertTrue(f.model.state.value.peerPending)
            assertFalse(f.model.state.value.busy)
            val dataGate = CompletableDeferred<Unit>(); f.gateway.actionGate = dataGate
            assertTrue(f.model.act(active, action)); f.queue.drain()
            assertEquals(index + 1, f.gateway.actions)
            assertTrue(original.cancellations > 0)
            assertTrue(f.model.state.value.busy)
            assertTrue(f.model.state.value.peerPending)
            if (index == 0) {
                original.finish(ManagedPeerStatus.ReportedCompleted); f.queue.drain()
                assertFalse(f.model.state.value.peerPending)
                assertTrue(f.model.state.value.busy)
                assertNull(f.model.state.value.peerReview?.receipt)
                dataGate.complete(Unit); f.queue.drain()
            } else {
                dataGate.complete(Unit); f.queue.drain()
                assertFalse(f.model.state.value.busy)
                assertTrue(f.model.state.value.peerPending)
                original.finish(ManagedPeerStatus.ReportedCompleted); f.queue.drain()
            }
            assertEquals("Done", f.model.state.value.notice)
            assertNull(f.model.state.value.error)
            assertEquals(listOf(active), f.model.state.value.folders)
            assertFalse(f.model.state.value.peerPending)
        }
        f.gateway.actionGate = null
        assertTrue(f.model.showPeerReports(active)); f.queue.drain()
        assertTrue(f.model.selectPeer(PEER)); assertTrue(f.model.checkPeer()); f.queue.drain()
        val retained = f.gateway.peerChecks.last()
        val count = f.gateway.peerChecks.size
        assertTrue(f.model.refresh()); f.queue.drain()
        assertEquals(0, retained.cancellations)
        assertEquals(count, f.gateway.peerChecks.size)
        retained.finish(ManagedPeerStatus.ReportedCompleted); f.queue.drain()
        assertEquals(ManagedPeerStatus.ReportedCompleted, f.model.state.value.peerReview!!.receipt!!.status)
        assertEquals(2, f.gateway.actions)
        assertEquals(0, f.gateway.approvals)
        assertEquals(0, f.gateway.starts)
    }

    @Test fun deviceReportRetainsOriginalThroughHideRebindAndUnknownOutcomeWithoutReplay() = fixture { f ->
        val active = activeRow()
        f.gateway.rows = listOf(active); f.gateway.first = emptyList()
        assertTrue(f.model.refresh()); f.queue.drain()
        assertTrue(f.model.showPeerReports(active)); f.queue.drain()
        assertTrue(f.model.selectPeer(PEER)); assertTrue(f.model.checkPeer()); f.queue.drain()
        val first = f.gateway.peerChecks.single()
        f.model.hidePeerReports(); f.queue.drain()
        assertTrue(first.cancellations > 0)
        assertTrue(f.model.state.value.peerPending)
        assertNull(f.model.state.value.peerReview)
        assertTrue(f.model.showPeerReports(active)); f.queue.drain()
        assertFalse(f.model.checkPeer())
        assertEquals(1, f.gateway.peerChecks.size)
        first.finish(ManagedPeerStatus.ReportedCompleted); f.queue.drain()
        assertFalse(f.model.state.value.peerPending)
        assertNull(f.model.state.value.peerReview?.receipt)
        assertTrue(f.model.refreshPeerDevices()); f.queue.drain()
        assertTrue(f.model.selectPeer(PEER)); assertTrue(f.model.checkPeer()); f.queue.drain()
        val old = f.gateway.peerChecks.last()
        val replacement = BINDING.copy(accountGeneration = 2, nonce = "2".repeat(32))
        f.gateway.actual = replacement
        f.model.bind(OWNER.copy(accountGeneration = 2))
        assertTrue(f.model.refresh()); f.queue.drain()
        assertTrue(f.model.state.value.peerPending)
        old.finish(ManagedPeerStatus.ReportedCompleted); f.queue.drain()
        assertNull(f.model.state.value.peerReview)
        assertEquals(replacement, f.model.state.value.binding)
        assertEquals(listOf(active), f.model.state.value.folders)
        f.gateway.losePeerOutcome = true
        assertTrue(f.model.showPeerReports(active)); f.queue.drain()
        assertTrue(f.model.selectPeer(PEER)); assertTrue(f.model.checkPeer()); f.queue.drain()
        val uncertain = f.gateway.peerChecks.last()
        assertTrue(f.model.state.value.peerPending)
        assertTrue(f.model.state.value.peerNeedsReconcile)
        assertFalse(f.model.checkPeer())
        assertTrue(f.model.reconcilePeerCheck()); f.queue.drain()
        assertTrue(f.model.state.value.peerPending)
        uncertain.finish(ManagedPeerStatus.Unavailable)
        assertTrue(f.model.reconcilePeerCheck()); f.queue.drain()
        assertFalse(f.model.state.value.peerPending)
        assertFalse(f.model.state.value.peerNeedsReconcile)
        assertEquals(3, f.gateway.peerChecks.size)
        assertEquals(2, uncertain.reconciliations)
        val cached = checkNotNull(f.model.state.value.peerReview?.receipt).copy(receiptAgeMs = 60_000, observedAtElapsedRealtimeMs = 1_000)
        assertEquals(1_000_000L - 65_000L, managedPeerCheckedAt(cached, 6_000, 1_000_000))
        assertNull(managedPeerCheckedAt(cached, 999, 1_000_000))
        assertNull(managedPeerCheckedAt(cached.copy(receiptAgeMs = Long.MAX_VALUE), 6_000, 1_000_000))
        assertEquals(0, f.gateway.actions)

        val metrics = JSONArray().put(JSONObject().put("account_public_key", "8".repeat(64))
            .put("device_id", "4".repeat(64)).put("generation", 4))
            .put(JSONObject().put("account_public_key", "9".repeat(64)).put("device_id", "5".repeat(64)).put("generation", 5))
        val people = JSONArray().put(JSONObject().put("public_key", "8".repeat(64)).put("display_name", "Alex").put("status", "connected"))
            .put(JSONObject().put("public_key", "9".repeat(64)).put("display_name", "Alex").put("status", "connected"))
        val ambiguous = managedPeerCandidates(ACCOUNT, metrics, JSONArray(), people)
        assertEquals(2, ambiguous.size)
        assertTrue(ambiguous.all { it.name == "Alex's device" && it.needsIdentity })
        f.gateway.peerCandidates = ambiguous
        assertTrue(f.model.refreshPeerDevices()); f.queue.drain()
        assertNull(f.model.state.value.peerReview!!.selected)
        assertFalse(f.model.selectPeer(ambiguous.first().target))
        f.model.peerDetails(true)
        assertTrue(f.model.selectPeer(ambiguous.first().target))
    }

    @Test fun callerStoppingObservationDisablesSyncAndSurvivesAnOmittedPageWithoutChangingSavedRow() = fixture { f ->
        val active = row().copy(phase = ManagedLocalPhase.Active,
            request = ManagedSyncRequestRecord.fromJson(request().toJson().put("revision", 1)
                .put("status", "approved").put("attachment_id", ID).put("selected_mode", "receive_only")))
        val stopping = ManagedSyncRequestRecord.fromJson(active.request.toJson().put("revision", 2).put("status", "stopping"))
        f.gateway.rows = listOf(active); f.gateway.first = listOf(stopping)
        assertTrue(f.model.refresh()); f.queue.drain()
        assertEquals(listOf(active), f.model.state.value.folders)
        assertEquals(stopping, f.model.state.value.observedRequest(active))
        assertTrue(f.model.act(active, ManagedFolderAction.Sync)); f.queue.drain()
        assertEquals(0, f.gateway.actions)
        assertTrue(f.model.state.value.error!!.contains("waiting for cleanup"))
        f.gateway.first = emptyList()
        assertTrue(f.model.refresh()); f.queue.drain()
        assertEquals(stopping, f.model.state.value.observedRequest(active))
        assertEquals(listOf(active), f.gateway.rows)
        f.gateway.actual = BINDING.copy(nonce = "2".repeat(32))
        assertTrue(f.model.refresh()); f.queue.drain()
        assertTrue(f.model.state.value.observedFolderRequests.isEmpty())
        assertEquals(active.request, f.model.state.value.observedRequest(active))
    }

    @Test fun folderStatusProjectionRejectsUnrelatedIdentityAndOlderRecords() = fixture { f ->
        val active = row().copy(phase = ManagedLocalPhase.Active,
            request = ManagedSyncRequestRecord.fromJson(request().toJson().put("revision", 2)
                .put("status", "approved").put("attachment_id", ID).put("selected_mode", "receive_only")))
        fun stopped() = active.request.toJson().put("revision", 3).put("status", "stopping")
        val wrongAccount = stopped().apply { getJSONObject("intent").put("expected_account", "9".repeat(64)) }
        val wrongOperation = stopped().apply { getJSONObject("operation_id").put("sequence", 2) }
        val changedIntent = stopped().apply { getJSONObject("intent").put("suggested_name", "Another folder") }
        for (json in listOf(wrongAccount, wrongOperation, changedIntent,
            stopped().put("attachment_id", "9".repeat(32)), stopped().put("selected_mode", "send_only"),
            stopped().put("revision", 1), stopped().put("revision", 2))) {
            f.gateway.rows = listOf(active); f.gateway.first = listOf(ManagedSyncRequestRecord.fromJson(json))
            assertTrue(f.model.refresh()); f.queue.drain()
            assertEquals(active.request, f.model.state.value.observedRequest(active))
            assertEquals(listOf(active), f.model.state.value.folders)
        }
    }

    @Test fun completedActivityReadsSavedFailureAndDoesNotReplayAnyAction() = fixture { f ->
        f.gateway.rows = listOf(row().copy(phase = ManagedLocalPhase.NeedsReview, lastSyncError = "Actual receive failed"))
        f.gateway.activities.value = ManagedCycleActivity(BINDING, ID, running = false)
        f.queue.drain()
        assertNull(f.model.state.value.activeAttachmentId)
        assertEquals("Actual receive failed", f.model.state.value.folders.single().lastSyncError)
        assertEquals(1, f.gateway.savedReads)
        assertEquals(0, f.gateway.approvals)
        assertEquals(0, f.gateway.starts)
        assertEquals(0, f.gateway.actions)
    }

    @Test fun newerActivityCancelsOldCompletionReadAndCannotReceiveItsSavedRows() = fixture { f ->
        val oldGate = CompletableDeferred<Unit>()
        f.gateway.savedGate = oldGate
        f.gateway.rows = listOf(row().copy(lastSyncError = "Old result"))
        f.gateway.activities.value = ManagedCycleActivity(BINDING, ID, running = false)
        f.queue.drain()
        assertEquals(1, f.gateway.savedReads)
        f.gateway.activities.value = ManagedCycleActivity(BINDING, ID)
        f.queue.drain()
        assertEquals(ID, f.model.state.value.activeAttachmentId)
        f.gateway.savedGate = null
        f.gateway.rows = listOf(row().copy(phase = ManagedLocalPhase.NeedsReview, lastSyncError = "New result"))
        oldGate.complete(Unit)
        f.gateway.activities.value = ManagedCycleActivity(BINDING, ID, running = false)
        f.queue.drain()
        assertEquals("New result", f.model.state.value.folders.single().lastSyncError)
        assertEquals(0, f.gateway.actions)
    }

    @Test fun completionReadCannotOverwriteAnInterveningModelOperation() = fixture { f ->
        f.gateway.rows = listOf(row())
        assertTrue(f.model.refresh()); f.queue.drain()
        val oldGate = CompletableDeferred<Unit>()
        f.gateway.savedGate = oldGate
        f.gateway.activities.value = ManagedCycleActivity(BINDING, ID, running = false)
        f.queue.drain()
        assertEquals(1, f.gateway.savedReads)
        val original = f.model.state.value.folders.single()
        f.gateway.rows = listOf(original.copy(phase = ManagedLocalPhase.NeedsReview, lastSyncError = "New operation result"))
        assertTrue(f.model.act(original, ManagedFolderAction.Pause)); f.queue.drain()
        assertEquals("New operation result", f.model.state.value.folders.single().lastSyncError)
        f.gateway.savedGate = null
        oldGate.complete(Unit)
        f.queue.drain()
        assertEquals(2, f.gateway.savedReads)
        assertEquals("New operation result", f.model.state.value.folders.single().lastSyncError)
        assertEquals(1, f.gateway.actions)
    }

    @Test fun activitySubscriptionRejectsOldOwnerAndOldNonceAfterReplacement() = fixture { f ->
        f.gateway.activities.value = ManagedCycleActivity(BINDING, ID)
        f.queue.drain()
        assertEquals(ID, f.model.state.value.activeAttachmentId)
        val next = BINDING.copy(nonce = "e".repeat(32))
        f.gateway.actual = next
        assertTrue(f.model.refresh()); f.queue.drain()
        assertNull(f.model.state.value.activeAttachmentId)
        f.gateway.activities.value = ManagedCycleActivity(next, ID)
        f.queue.drain()
        assertEquals(ID, f.model.state.value.activeAttachmentId)
        f.model.bind(OWNER.copy(accountGeneration = 2))
        f.gateway.activities.value = ManagedCycleActivity(next, ID)
        f.queue.drain()
        assertNull(f.model.state.value.activeAttachmentId)
        assertEquals(0, f.gateway.actions)
    }

    @Test fun activityCountsStayWithTheOriginalRunAndAccount() = fixture { f ->
        val active = ManagedCycleActivity(BINDING, ID)
        f.gateway.activities.value = active
        f.queue.drain()
        assertNull(f.model.state.value.activeCycle?.progress)
        val counts = ManagedFolderRunProgress(2, 5)
        f.gateway.activities.value = ManagedCycleActivity(BINDING, ID, progress = counts, cycle = active.cycle)
        f.queue.drain()
        assertEquals(counts, f.model.state.value.activeCycle?.progress)
        f.gateway.activities.value = ManagedCycleActivity(BINDING, ID, running = false, cycle = active.cycle)
        f.queue.drain()
        assertNull(f.model.state.value.activeCycle)
        f.gateway.activities.value = ManagedCycleActivity(BINDING, ID)
        f.queue.drain()
        assertNull(f.model.state.value.activeCycle?.progress)
        f.model.bind(OWNER.copy(accountGeneration = 2))
        f.gateway.activities.value = ManagedCycleActivity(BINDING, ID, progress = counts, cycle = active.cycle)
        f.queue.drain()
        assertNull(f.model.state.value.activeCycle)
        assertEquals(0, f.gateway.actions)
    }

    @Test fun stoppingTheModelObserverDoesNotStopOrEraseRuntimeActivity() = fixture { f ->
        val active = ManagedCycleActivity(BINDING, ID)
        f.gateway.activities.value = active
        f.queue.drain()
        assertEquals(ID, f.model.state.value.activeAttachmentId)
        f.scope.cancel(); f.queue.drain()
        assertNull(f.model.state.value.activeAttachmentId)
        assertSame(active, f.gateway.activities.value)
        assertEquals(0, f.gateway.actions)
    }

    @Test fun cancellationAfterCommittedApprovalKeepsTheApprovedNoticeAndCannotReplayPicker() = fixture { f ->
        f.gateway.cancelStart = true
        val selection = f.select()
        assertTrue(f.model.pickerResult(selection.token, URI, 0)); f.queue.drain()
        assertEquals(1, f.gateway.approvals)
        assertEquals(1, f.gateway.starts)
        assertEquals(ManagedLocalPhase.Active, f.model.state.value.folders.single().phase)
        assertEquals("Folder approved.", f.model.state.value.notice)
        assertTrue(f.model.state.value.error!!.contains("Synthetic initial-start cancellation"))
        assertFalse(f.model.state.value.busy)
        assertFalse(f.model.pickerResult(selection.token, URI, 0))
        assertTrue(f.model.refresh()); f.queue.drain()
        assertEquals(1, f.gateway.approvals)
        assertEquals(1, f.gateway.starts)
    }

    @Test fun committedApprovalSurvivesOwnerReplacementBeforeFirstStartWithoutPickerReplay() = fixture { f ->
        f.gateway.replaceOwnerAfterApproval = true
        val selection = f.select()
        assertTrue(f.model.pickerResult(selection.token, URI, 0)); f.queue.drain()
        assertEquals(1, f.gateway.approvals)
        assertEquals(1, f.gateway.starts)
        assertEquals(ManagedLocalPhase.Active, f.model.state.value.folders.single().phase)
        assertTrue(f.model.state.value.notice!!.startsWith("Folder approved, but first sync could not start:"))
        assertFalse(f.model.pickerResult(selection.token, URI, 0))
        assertTrue(f.model.refresh()); f.queue.drain()
        assertEquals(1, f.gateway.approvals)
        assertEquals(1, f.gateway.starts)
    }

    @Test fun busyRuntimeDefersWithoutClaimingFirstSyncStartedOrQueued() = fixture { f ->
        f.gateway.startResult = ManagedInitialSync.DeferredBusy
        val selection = f.select()
        assertTrue(f.model.pickerResult(selection.token, URI, 0)); f.queue.drain()
        assertFalse(f.model.state.value.busy)
        assertTrue(f.model.state.value.notice!!.contains("wait for automatic background sync"))
        assertFalse(f.model.state.value.notice!!.contains("started"))
        assertEquals(1, f.gateway.starts)
    }

    @Test fun uncertainApprovalNeverDispatchesFirstCycle() = fixture { f ->
        f.gateway.failApprovalAfterReserve = true
        val selection = f.select()
        assertTrue(f.model.pickerResult(selection.token, URI, 0)); f.queue.drain()
        assertEquals(1, f.gateway.approvals)
        assertEquals(0, f.gateway.starts)
        assertEquals(ManagedLocalPhase.ApprovalPending, f.model.state.value.folders.single().phase)
    }

    @Test fun replacedOwnerRejectsOriginalPickerBeforeAnyGrantOrApproval() = fixture { f ->
        val selection = f.select()
        f.model.bind(OWNER.copy(accountGeneration = 2))
        assertFalse(f.model.pickerResult(selection.token, URI, 0))
        f.queue.drain()
        assertEquals(0, f.gateway.approvals)
        assertNull(f.model.state.value.picker)
    }

    @Test fun missingProcessTokenIsNotReconstructedFromRestoredActivityText() = fixture { f ->
        val selection = f.select()
        val replacement = ManagedFoldersUiModel(f.gateway, f.scope)
        replacement.bind(OWNER)
        assertTrue(replacement.refresh())
        f.queue.drain()
        assertFalse(replacement.pickerResult(selection.token, URI, 0))
        f.queue.drain()
        assertEquals(0, f.gateway.approvals)
        f.model.cancelPicker(selection.token)
    }

    @Test fun duplicatePickerDeliveryCannotRepeatApprovalEvenWhileFirstCallIsQueued() = fixture { f ->
        val selection = f.select()
        assertTrue(f.model.pickerResult(selection.token, URI, 0))
        assertFalse(f.model.pickerResult(selection.token, URI, 0))
        f.queue.drain()
        assertEquals(1, f.gateway.approvals)
        assertFalse(f.model.state.value.busy)
    }

    @Test fun temporarilyUnknownActivityOwnerStillValidatesRetainedPickerAndKeepsAcceptedWork() = fixture { f ->
        val selection = f.select()
        f.model.bind(null)
        assertEquals(selection, f.model.state.value.picker)
        f.gateway.gate = CompletableDeferred()
        assertTrue(f.model.pickerResult(selection.token, URI, 0))
        f.queue.drain()
        assertEquals(1, f.gateway.approvals)
        assertTrue(f.model.state.value.busy)
        f.model.bind(null)
        assertTrue(f.model.state.value.busy)
        assertFalse(f.model.refresh())
        f.gateway.gate!!.complete(Unit)
        f.queue.drain()
        assertFalse(f.model.state.value.busy)
        assertEquals(1, f.gateway.approvals)
        assertNotNull(f.model.state.value.notice)
    }

    @Test fun changedRetainedNonceRejectsPickerWithoutInvokingGrantBoundary() = fixture { f ->
        val selection = f.select()
        f.gateway.actual = BINDING.copy(nonce = "e".repeat(32))
        assertTrue(f.model.pickerResult(selection.token, URI, 0))
        f.queue.drain()
        assertEquals(0, f.gateway.approvals)
        assertNotNull(f.model.state.value.error)
        assertNull(f.model.state.value.picker)
    }

    @Test fun uncertainApprovalExposesDurableReservationWithoutAutomaticReplay() = fixture { f ->
        f.gateway.failApprovalAfterReserve = true
        val selection = f.select()
        assertTrue(f.model.pickerResult(selection.token, URI, 0))
        f.queue.drain()
        assertEquals(1, f.gateway.approvals)
        assertEquals(ManagedLocalPhase.ApprovalPending, f.model.state.value.folders.single().phase)
        assertNotNull(f.model.state.value.error)
        assertTrue(f.model.refresh())
        f.queue.drain()
        assertEquals(1, f.gateway.approvals)
        assertEquals(1, f.model.state.value.folders.size)
    }

    @Test fun cancelledSelectionDoesNotAcquirePermissionAndCannotBeReplayed() = fixture { f ->
        val selection = f.select()
        assertTrue(f.model.pickerResult(selection.token, null, 0))
        assertFalse(f.model.pickerResult(selection.token, URI, 0))
        f.queue.drain()
        assertEquals(0, f.gateway.approvals)
        assertFalse(f.model.state.value.busy)
    }

    @Test fun failedFolderActionKeepsExactRecoveryTargetAndDoesNotRetryOnRefresh() = fixture { f ->
        f.gateway.rows = listOf(row())
        assertTrue(f.model.refresh()); f.queue.drain()
        f.gateway.failAction = true
        assertTrue(f.model.act(f.gateway.rows.single(), ManagedFolderAction.Remove))
        f.queue.drain()
        assertEquals(ID, f.model.state.value.failedAttachment)
        assertEquals(1, f.gateway.actions)
        assertTrue(f.model.refresh()); f.queue.drain()
        assertEquals(1, f.gateway.actions)
        assertEquals(ID, f.model.state.value.failedAttachment)
    }

    @Test fun paginationKeepsExactRequestsAndCursorWithoutTreatingEmptyFilteredPageAsComplete() = fixture { f ->
        f.gateway.first = (1L..8L).map { request(sequence = it) }
        f.gateway.second = listOf(request(sequence = 9))
        assertTrue(f.model.refresh()); f.queue.drain()
        assertEquals(8, f.model.state.value.requests.size)
        assertEquals(8L, f.model.state.value.nextPage!!.sequence)
        assertTrue(f.model.loadMore()); f.queue.drain()
        assertEquals((1L..9L).toList(), f.model.state.value.requests.map { it.operationId.sequence })
        assertNull(f.model.state.value.nextPage)
    }

    @Test fun mixedAccountStoreAndFailedActionReloadExposeOnlyCurrentAccountWithoutDeletingOthers() = fixture { f ->
        val wire = request().toJson()
        wire.getJSONObject("intent").put("expected_account", "9".repeat(64))
        val foreignRequest = ManagedSyncRequestRecord.fromJson(wire)
        val foreign = row().copy(attachmentId = "e".repeat(32), request = foreignRequest)
        f.gateway.rows = listOf(row(), foreign)
        f.gateway.first = listOf(request(), foreignRequest)
        assertTrue(f.model.refresh()); f.queue.drain()
        assertEquals(listOf(ID), f.model.state.value.folders.map { it.attachmentId })
        assertEquals(listOf(request()), f.model.state.value.requests)
        assertThrows(IllegalStateException::class.java) {
            f.model.beginApproval(foreignRequest, "Wrong account", ManagedSyncMode.ReceiveOnly)
        }
        f.gateway.failAction = true
        assertTrue(f.model.act(row(), ManagedFolderAction.Remove)); f.queue.drain()
        assertEquals(listOf(ID), f.model.state.value.folders.map { it.attachmentId })
        assertEquals(listOf(row(), foreign), f.gateway.rows)
        // A full raw page belonging to another account still advances its cursor.
        f.gateway.first = (1L..8L).map { request(account = foreignRequest.intent.expectedAccount, sequence = it) }
        val later = request(sequence = 9)
        f.gateway.second = listOf(later)
        assertTrue(f.model.refresh()); f.queue.drain()
        assertTrue(f.model.state.value.requests.isEmpty())
        assertNotNull(f.model.state.value.nextPage)
        assertTrue(f.model.loadMore()); f.queue.drain()
        assertEquals(listOf(later), f.model.state.value.requests)
    }

    @Test fun preservedCopyReviewIsBoundToExactRowAndNeverDispatchesSyncOrRemoval() = fixture { f ->
        f.gateway.rows = listOf(row())
        assertTrue(f.model.refresh()); f.queue.drain()
        assertTrue(f.model.reviewCopies(row())); f.queue.drain()
        val review = checkNotNull(f.model.state.value.copyReview)
        assertEquals(row(), review.row)
        assertEquals("saved-copy.txt", review.details.copies.single().savedName)
        assertEquals(0, f.gateway.actions)
        assertEquals(0, f.gateway.approvals)
        f.model.hideCopies()
        assertNull(f.model.state.value.copyReview)
    }

    @Test fun staleAccountCompletionCannotRevealPreviousFoldersCopyLocations() = fixture { f ->
        f.gateway.rows = listOf(row())
        assertTrue(f.model.refresh()); f.queue.drain()
        f.gateway.gate = CompletableDeferred()
        assertTrue(f.model.reviewCopies(row())); f.queue.drain()
        f.model.bind(OWNER.copy(accountGeneration = 2))
        f.gateway.gate!!.complete(Unit); f.queue.drain()
        assertNull(f.model.state.value.copyReview)
        assertEquals(0, f.gateway.actions)
    }

    @Test fun mismatchedCopyBindingIsRejectedWithoutInventingCleanupDebt() = fixture { f ->
        f.gateway.rows = listOf(row())
        assertTrue(f.model.refresh()); f.queue.drain()
        f.gateway.wrongCopyBinding = true
        assertTrue(f.model.reviewCopies(row())); f.queue.drain()
        assertNull(f.model.state.value.copyReview)
        assertNotNull(f.model.state.value.error)
        assertNull(f.model.state.value.failedAttachment)
        assertEquals(0, f.gateway.actions)
    }

    private class QueueDispatcher : CoroutineDispatcher() {
        private val queue = ArrayDeque<Runnable>()
        val pendingCount: Int get() = queue.size
        override fun dispatch(context: CoroutineContext, block: Runnable) { queue.addLast(block) }
        fun drain() { while (queue.isNotEmpty()) queue.removeFirst().run() }
    }
    private class FakeGateway : ManagedFoldersGateway {
        val activities = MutableStateFlow<ManagedCycleActivity?>(null)
        override suspend fun activity(binding: ManagedNativeBinding) = activities
        var savedReads = 0
        var savedGate: CompletableDeferred<Unit>? = null
        var actual = BINDING
        var first = listOf(request())
        var second = emptyList<ManagedSyncRequestRecord>()
        var rows = emptyList<ManagedAttachment>()
        var approvals = 0
        var actions = 0
        var actionGate: CompletableDeferred<Unit>? = null
        var peerCandidates = listOf(ManagedPeerCandidate(PEER, "Work laptop", false))
        val peerChecks = mutableListOf<FakePeerCheck>()
        var losePeerOutcome = false
        var failPeerInventory = false
        override suspend fun peerCandidates(binding: ManagedNativeBinding, row: ManagedAttachment, cancelled: Deferred<Unit>): List<ManagedPeerCandidate> {
            check(!failPeerInventory) { "Fixture inventory unavailable" }
            return peerCandidates
        }
        override suspend fun startPeerCheck(binding: ManagedNativeBinding, row: ManagedAttachment, target: ManagedPeerTarget): ManagedPeerCheck =
            FakePeerCheck(ManagedPeerQuery(peerChecks.size.toLong() + 1, binding, "7".repeat(32), row.request, target), losePeerOutcome)
                .also(peerChecks::add)
        var gate: CompletableDeferred<Unit>? = null
        var failApprovalAfterReserve = false
        var starts = 0
        var replaceOwnerAfterApproval = false
        var cancelStart = false
        var startResult = ManagedInitialSync.Started
        var failAction = false
        var wrongCopyBinding = false
        var copySnapshot: ((ManagedFolderEngineBinding) -> ManagedPreservedCopies)? = null
        override suspend fun binding(owner: ManagedFoldersOwner) = actual.takeIf {
            it.account == owner.account && it.accountGeneration == owner.accountGeneration && it.providerGeneration == owner.providerGeneration
        }
        override suspend fun page(binding: ManagedNativeBinding, after: ManagedPageCursor?) =
            ManagedFoldersPage(rows, if (after == null) first else second)
        override suspend fun saved(binding: ManagedNativeBinding): List<ManagedAttachment> {
            savedReads++
            val snapshot = rows
            savedGate?.await()
            return snapshot
        }
        override suspend fun preservedCopies(binding: ManagedNativeBinding, row: ManagedAttachment): ManagedPreservedCopies {
            gate?.await()
            val local = ManagedFolderEngineBinding(if (wrongCopyBinding) "e".repeat(32) else row.attachmentId,
                row.request.appId, binding.account, row.request.operationId.namespace, row.request.operationId.sequence,
                row.request.intent.descriptor.setId, row.treeUri, row.localName, SyncMode.ReceiveOnly)
            return copySnapshot?.invoke(local) ?: ManagedPreservedCopies(local, true, 1, 1000, false,
                listOf(ManagedPreservedCopy("document.txt", "saved-copy.txt", false, "replace")))
        }
        override suspend fun approve(selection: ManagedApprovalSelection, uri: Uri, flags: Int): ManagedAttachment {
            approvals++
            gate?.await()
            rows = listOf(row())
            if (failApprovalAfterReserve) error("Native approval reply lost after durable root reservation")
            val pending = rows.single()
            val approvedRequest = ManagedSyncRequestRecord.fromJson(pending.request.toJson()
                .put("revision", pending.request.revision + 1)
                .put("status", ManagedSyncStatus.Approved.wire)
                .put("attachment_id", pending.attachmentId)
                .put("selected_mode", pending.mode.wire))
            val approved = pending.copy(request = approvedRequest, phase = ManagedLocalPhase.Active,
                version = pending.version + 1)
            rows = listOf(approved)
            if (replaceOwnerAfterApproval) actual = BINDING.copy(nonce = "e".repeat(32))
            return approved
        }
        override suspend fun startApproved(binding: ManagedNativeBinding, row: ManagedAttachment): ManagedInitialSync {
            starts++
            if (cancelStart) throw CancellationException("Synthetic initial-start cancellation")
            check(binding == actual) { "The original owner is unavailable" }
            return startResult
        }
        override suspend fun decline(binding: ManagedNativeBinding, request: ManagedSyncRequestRecord) { error("Not part of this fixture") }
        override suspend fun act(binding: ManagedNativeBinding, row: ManagedAttachment, action: ManagedFolderAction): String? {
            actions++
            actionGate?.await()
            if (failAction) error("Native stop outcome unknown")
            return "Done"
        }
    }
    private class FakePeerCheck(val query: ManagedPeerQuery, private val loseOutcome: Boolean) : ManagedPeerCheck {
        private val completed = CompletableDeferred<ManagedPeerObservation>()
        var cancellations = 0
        var reconciliations = 0
        override fun cancel() { cancellations++ }
        override suspend fun await(): ManagedPeerObservation {
            if (loseOutcome) error("Synthetic original reply loss")
            return completed.await()
        }
        override suspend fun reconcile(): ManagedPeerObservation {
            reconciliations++
            return if (completed.isCompleted) completed.await() else ManagedPeerObservation(false, null)
        }
        fun finish(status: ManagedPeerStatus) {
            val reported = status in setOf(ManagedPeerStatus.ReportedRunning, ManagedPeerStatus.ReportedCompleted)
            val receipt = ManagedPeerReceipt(query, status, if (reported) 25_000 else null, if (reported) 12 else null,
                0, if (status == ManagedPeerStatus.ReportedCompleted) ManagedPeerCounts(2, 3, 0, 1, 0, 1) else null,
                android.os.SystemClock.elapsedRealtime())
            completed.complete(ManagedPeerObservation(true, receipt))
        }
    }
    private class Fixture : AutoCloseable {
        val queue = QueueDispatcher()
        val scope = CoroutineScope(SupervisorJob() + queue)
        val gateway = FakeGateway()
        val model = ManagedFoldersUiModel(gateway, scope)
        init { model.bind(OWNER); check(model.refresh()); queue.drain() }
        fun select() = model.beginApproval(model.state.value.requests.single(), "Extension data", ManagedSyncMode.ReceiveOnly)
        override fun close() {
            gateway.gate?.complete(Unit); gateway.savedGate?.complete(Unit); gateway.actionGate?.complete(Unit)
            gateway.peerChecks.forEach { it.finish(ManagedPeerStatus.Cancelled) }
            queue.drain(); scope.cancel(); queue.drain()
        }
    }
    private fun fixture(block: (Fixture) -> Unit) = Fixture().use(block)
    companion object {
        private val ACCOUNT = "a".repeat(64)
        private val ID = "d".repeat(32)
        private val OWNER = ManagedFoldersOwner(ACCOUNT, 1, "f".repeat(64))
        private val BINDING = ManagedNativeBinding(ACCOUNT, 1, OWNER.providerGeneration, "1".repeat(32))
        private val URI = Uri.parse("content://owned.fixture/tree/one")
        private val PEER = ManagedPeerTarget(ACCOUNT, "6".repeat(64), 4)
        private fun activeRow() = row().copy(phase = ManagedLocalPhase.Active,
            request = ManagedSyncRequestRecord.fromJson(request().toJson().put("revision", 1)
                .put("status", "approved").put("attachment_id", ID).put("selected_mode", "receive_only")))
        private fun row() = ManagedAttachment(ID, request(), URI.toString(), "Extension data",
            ManagedSyncMode.ReceiveOnly, ManagedLocalPhase.ApprovalPending, 1)
        private fun request(account: String = ACCOUNT, sequence: Long = 1): ManagedSyncRequestRecord {
            val app = "example.extension"
            val set = "c".repeat(32)
            val bundle = JSONArray()
            listOf("files" to "hyperdrive", "manifest" to "key_value", "entries" to "append_only_log").forEachIndexed { index, (suffix, kind) ->
                bundle.put(JSONObject().put("key", JSONObject().put("app_id", app).put("resource_id", "sync/$set/$suffix"))
                    .put("display_name", suffix).put("kind", kind).put("public_key", (index + 1).toString().repeat(64))
                    .put("metadata", JSONObject().put("centeralsync.set_id", set).put("centeralsync.alpha", "true").put("centeralsync.name", "Extension")))
            }
            val intent = JSONObject().put("expected_account", account).put("expected_bundle", bundle)
                .put("descriptor", JSONObject().put("kind", "centeral_sync_v1")
                    .put("descriptor", JSONObject().put("set_id", set).put("name", "Extension")))
                .put("suggested_name", "Extension data")
            return ManagedSyncRequestRecord.fromJson(JSONObject().put("app_id", app)
                .put("operation_id", JSONObject().put("namespace", "b".repeat(32)).put("sequence", sequence))
                .put("intent", intent).put("revision", 0).put("status", "pending")
                .put("attachment_id", JSONObject.NULL).put("selected_mode", JSONObject.NULL))
        }
    }
}


private fun View.visibleDescendants(): Sequence<View> = sequence {
    if (visibility == View.VISIBLE) {
        yield(this@visibleDescendants)
        val group = this@visibleDescendants as? ViewGroup
        if (group != null) for (child in group.children) yieldAll(child.visibleDescendants())
    }
}

private fun View.buttonOrSelf() = generateSequence(this) { it.parent as? View }
    .firstOrNull { it is smallthingz.ui.components.NativeMaterialButtonView } ?: this

private val View.size get() = IntSize(width, height)
private val View.positionInRoot: Offset get() {
    val location = IntArray(2)
    getLocationInWindow(location)
    val content = rootView.findViewById<ViewGroup>(android.R.id.content)
    val origin = IntArray(2)
    content?.getChildAt(0)?.getLocationInWindow(origin)
    return Offset((location[0] - origin[0]).toFloat(), (location[1] - origin[1]).toFloat())
}

private val View.boundsInRoot: Rect get() {
    val clip = android.graphics.Rect()
    if (!getLocalVisibleRect(clip)) return Rect.Zero
    // Android returns the local visible rect in scrolled content coordinates.
    // getLocationInWindow locates the View itself and already includes ancestor scrolling.
    clip.offset(-scrollX, -scrollY)
    val origin = positionInRoot
    return Rect(origin.x + clip.left, origin.y + clip.top, origin.x + clip.right, origin.y + clip.bottom)
}

private val View.touchBoundsInRoot: Rect get() {
    val origin = positionInRoot
    return Rect(origin.x, origin.y, origin.x + width, origin.y + height)
}

private fun View.renderedParagraph() = checkNotNull((this as ParagraphView).currentParagraph)
private fun View.renderedColor() = checkNotNull((this as ParagraphView).createOriginalSemanticsParagraph())
    .intrinsics.style.color.toArgb()
