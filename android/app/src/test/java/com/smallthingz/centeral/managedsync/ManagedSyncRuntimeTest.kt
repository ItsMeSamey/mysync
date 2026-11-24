package com.smallthingz.centeral.managedsync

import android.app.Application
import android.content.Context
import android.os.Looper
import com.smallthingz.centeral.LocalProviderOwner
import com.smallthingz.centeral.managedCallerStopNotice
import com.smallthingz.centeral.transfer.TransferForegroundSession
import com.smallthingz.centeralsync.ManagedFolderEngineBinding
import com.smallthingz.centeralsync.ManagedFolderEngineOutcome
import com.smallthingz.centeralsync.ManagedFolderRunProgress
import com.smallthingz.centeralsync.ManagedFolderRunBundle
import com.smallthingz.centeralsync.ManagedFolderRunCompletion
import com.smallthingz.centeralsync.SyncMode
import com.smallthingz.centeralsync.SyncFeatureHost
import com.smallthingz.centeralsync.SyncProviderTransport
import com.smallthingz.centeralsync.SyncRootReservationBackend
import com.smallthingz.centeral.transfer.DirectoryChannelShadowBlockGuardOs
import java.io.File
import java.io.IOException
import java.util.UUID
import java.util.concurrent.Callable
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.ExecutionException
import java.util.concurrent.Executors
import java.util.concurrent.Future
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.locks.LockSupport
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.LooperMode

/** Real process actor, SQLite ledger, typed facade and foreground handler; fake JNI and engine only. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = ManagedSyncRuntimeTest.Host::class,
    manifest = Config.NONE, packageName = "com.smallthingz.centeral.qa",
    shadows = [ManagedStoreDirectoryShadowLinux::class, DirectoryChannelShadowBlockGuardOs::class])
@LooperMode(LooperMode.Mode.PAUSED)
class ManagedSyncRuntimeTest {
    @Test fun autonomousCallerStopPreservesIdleFolderAndDuplicateDoesNotDispatchAgain() = fixture { f ->
        val before = f.recordPreviousSuccess()
        // A cold root snapshot opens the export ledger on the same I/O worker used by runtime actions.
        val roots = f.await(f.submit { f.app.roots.retainedRoots() })
        val stopping = f.calls.cancelFromCaller()
        val owner = LocalProviderOwner(ACCOUNT, f.runtime.binding.providerGeneration)
        val request = JSONObject().put("operation", "cancel_managed_folder_sync")
            .put("operation_id", before.request.operationId.toJson()).put("expected_revision", before.request.revision)
        val response = JSONObject().put("result", "managed_folder_sync")
            .put("provider_generation", owner.providerGeneration).put("data", stopping.toJson())
        val notice = checkNotNull(managedCallerStopNotice(owner, before.request.appId, request.toString(), response.toString()))
        assertEquals(owner, notice.owner)
        assertEquals(before.request.appId, notice.appId)
        assertEquals(before.request.operationId, notice.operationId)
        // Exercise the real typed parser and runtime; this fixture does not instantiate Binder/ProcessOwner.
        f.await(f.submit { f.runtime.reconcileCallerStops(f.runtime.binding, notice.appId, notice.operationId) })
        val stopped = f.store.snapshot().single()
        assertEquals(ManagedSyncStatus.Stopped, stopped.request.status)
        assertEquals(ManagedLocalPhase.Stopping, stopped.phase)
        assertEquals(stopping, f.calls.lastStopExpected)
        assertEquals(before.attachmentId, stopped.attachmentId)
        assertEquals(before.request.intent, stopped.request.intent)
        assertEquals(before.treeUri, stopped.treeUri)
        assertEquals(before.localName, stopped.localName)
        assertEquals(before.mode, stopped.mode)
        assertEquals(before.lastCompletedSyncMs, stopped.lastCompletedSyncMs)
        assertEquals(roots, f.await(f.submit { f.app.roots.retainedRoots() }))
        assertEquals(1, f.calls.count("stop"))
        f.await(f.submit { f.runtime.reconcileCallerStops(f.runtime.binding, before.request.appId, before.request.operationId) })
        assertEquals(stopped, f.store.snapshot().single())
        assertEquals(1, f.calls.count("stop"))
        assertEquals(0, f.engine.runs)
        assertEquals(0, f.engine.recoveries)
        assertEquals(0, f.engine.removals)
    }

    @Test fun autonomousCallerStopWaitsForActualCycleCloseAcknowledgementAndForegroundRelease() = fixture { f ->
        val before = f.recordPreviousSuccess()
        val roots = f.await(f.submit { f.app.roots.retainedRoots() })
        f.engine.gated = true
        assertEquals(ManagedInitialSync.Started, f.await(f.submit { f.runtime.startApprovedAttachment(before) }))
        f.until { f.engine.entered.isCompleted }
        val activity = f.runtime.activityFor(f.runtime.binding)
        f.engine.emitProgress(ManagedFolderRunProgress(1, 3))
        assertEquals(ManagedFolderRunProgress(1, 3), activity.value!!.progress)
        f.calls.cancelFromCaller()
        val stopping = f.submit { f.runtime.reconcileCallerStops(f.runtime.binding, before.request.appId, before.request.operationId) }
        f.until { f.engine.cleanupEntered.isCompleted }
        assertTrue(activity.value!!.running)
        assertNull(activity.value!!.progress)
        f.engine.emitProgress(ManagedFolderRunProgress(2, 3))
        assertNull(activity.value!!.progress)
        assertFalse(stopping.isDone)
        assertEquals(0, f.calls.count("stop"))
        assertNotNull(f.store.cycle(ID))
        assertEquals(before, f.store.snapshot().single())
        assertEquals(roots, f.await(f.submit { f.app.roots.retainedRoots() }))
        f.engine.allowClose.complete(Unit)
        f.await(stopping)
        val order = listOf("engine:closed", "native:finish", "native:acknowledge_cycle_completion", "foreground:release", "native:stop")
            .map { event -> f.events.indexOf(event).also { assertTrue("Missing lifecycle event: $event", it >= 0) } }
        assertTrue(order.zipWithNext().all { (first, next) -> first < next })
        val stopped = f.store.snapshot().single()
        assertEquals(ManagedSyncStatus.Stopped, stopped.request.status)
        assertEquals(ManagedLocalPhase.Stopping, stopped.phase)
        assertEquals(before.treeUri, stopped.treeUri)
        assertEquals(before.localName, stopped.localName)
        assertEquals(before.mode, stopped.mode)
        assertEquals(before.lastCompletedSyncMs, stopped.lastCompletedSyncMs)
        assertEquals(roots, f.await(f.submit { f.app.roots.retainedRoots() }))
        assertNull(f.store.cycle(ID))
        assertNull(f.store.pendingAcknowledgement(ID))
        assertTrue(f.calls.acknowledged)
        assertEquals(1, f.calls.count("begin"))
        assertEquals(1, f.calls.count("finish"))
        assertEquals(1, f.calls.count("acknowledge_cycle_completion"))
        assertEquals(1, f.calls.count("stop"))
        assertEquals(1, f.engine.runs)
        assertEquals(0, f.engine.recoveries)
        assertEquals(0, f.engine.removals)
    }

    @Test fun autonomousCallerStopLostReplyRetainsOriginalCommandWithoutAutomaticReplay() = fixture { f ->
        val before = f.recordPreviousSuccess()
        val roots = f.await(f.submit { f.app.roots.retainedRoots() })
        f.calls.cancelFromCaller()
        f.calls.loseReply = "stop"
        assertThrows(ManagedCommandUncertain::class.java) {
            f.await(f.submit { f.runtime.reconcileCallerStops(f.runtime.binding, before.request.appId, before.request.operationId) })
        }
        val failed = f.store.snapshot().single()
        assertEquals(ManagedLocalPhase.NeedsReview, failed.phase)
        assertTrue(failed.lastSyncError!!.startsWith("Stop cleanup requires review:"))
        assertEquals("stop", f.native.pendingCommand())
        assertEquals(ID, f.native.pendingAttachmentId())
        val listCount = f.calls.count("list")
        assertThrows(IllegalStateException::class.java) {
            f.await(f.submit { f.runtime.reconcileCallerStops(f.runtime.binding) })
        }
        assertEquals(listCount, f.calls.count("list"))
        assertEquals(1, f.calls.count("stop"))
        assertEquals("stop", f.native.pendingCommand())
        assertEquals(failed, f.store.snapshot().single())
        assertEquals(before.treeUri, failed.treeUri)
        assertEquals(before.lastCompletedSyncMs, failed.lastCompletedSyncMs)
        assertEquals(roots, f.await(f.submit { f.app.roots.retainedRoots() }))
        assertEquals(0, f.engine.runs)
        assertEquals(0, f.engine.removals)
        // Only explicit recovery may consume the original cached Stop result and clear its marker.
        val recovered = f.await(f.submit { f.runtime.recover(ID) })
        assertEquals(ManagedSyncStatus.Stopped, recovered.request.status)
        assertNull(recovered.lastSyncError)
        assertFalse(f.native.hasUncertainCommand())
        f.await(f.submit { f.runtime.reconcileCallerStops(f.runtime.binding) })
        assertEquals(1, f.calls.count("stop"))
        assertEquals(recovered, f.store.snapshot().single())
        assertEquals(roots, f.await(f.submit { f.app.roots.retainedRoots() }))
        assertEquals(0, f.engine.runs)
        assertEquals(0, f.engine.removals)
    }

    @Test fun autonomousCallerStopRejectsChangedAttachmentWithoutAdoptingOrRemovingIt() = fixture { f ->
        val before = f.recordPreviousSuccess()
        val roots = f.await(f.submit { f.app.roots.retainedRoots() })
        f.calls.cancelFromCaller("9".repeat(32))
        assertThrows(IllegalArgumentException::class.java) {
            f.await(f.submit { f.runtime.reconcileCallerStops(f.runtime.binding, before.request.appId, before.request.operationId) })
        }
        val failed = f.store.snapshot().single()
        assertEquals(before.request, failed.request)
        assertEquals(before.attachmentId, failed.attachmentId)
        assertEquals(before.treeUri, failed.treeUri)
        assertEquals(before.lastCompletedSyncMs, failed.lastCompletedSyncMs)
        assertEquals(ManagedLocalPhase.NeedsReview, failed.phase)
        assertTrue(failed.lastSyncError!!.startsWith("Stop cleanup requires review:"))
        f.await(f.submit { f.runtime.reconcileCallerStops(f.runtime.binding) })
        assertEquals(failed, f.store.snapshot().single())
        assertEquals(0, f.calls.count("stop"))
        assertEquals(0, f.engine.runs)
        assertEquals(0, f.engine.removals)
        assertEquals(roots, f.await(f.submit { f.app.roots.retainedRoots() }))
        assertFalse(f.native.hasUncertainCommand())
    }

    @Test fun autonomousCallerStopRejectsStaleRuntimeBindingBeforeAnyNativeAction() = fixture { f ->
        val before = f.recordPreviousSuccess()
        f.calls.cancelFromCaller()
        for (stale in listOf(f.runtime.binding.copy(nonce = "9".repeat(32)),
            f.runtime.binding.copy(providerGeneration = "e".repeat(64)),
            f.runtime.binding.copy(accountGeneration = f.runtime.binding.accountGeneration + 1))) {
            assertThrows(IllegalArgumentException::class.java) {
                f.await(f.submit { f.runtime.reconcileCallerStops(stale) })
            }
        }
        assertEquals(before, f.store.snapshot().single())
        assertEquals(0, f.calls.count("list"))
        assertEquals(0, f.calls.count("stop"))
        assertEquals(0, f.engine.runs)
        assertEquals(0, f.engine.removals)
    }

    @Test fun autonomousStartupScanFindsDurableCallerStopWithoutBinderHint() = fixture { f ->
        val before = f.recordPreviousSuccess()
        val roots = f.await(f.submit { f.app.roots.retainedRoots() })
        f.await(f.submit { f.runtime.reconcileCallerStops(f.runtime.binding) })
        assertEquals(before, f.store.snapshot().single())
        assertEquals(0, f.calls.count("stop"))
        // No targeted process callback is invoked: the same startup/Worker scan discovers native state.
        f.calls.cancelFromCaller()
        f.await(f.submit { f.runtime.reconcileCallerStops(f.runtime.binding) })
        val stopped = f.store.snapshot().single()
        assertEquals(ManagedSyncStatus.Stopped, stopped.request.status)
        assertEquals(before.treeUri, stopped.treeUri)
        assertEquals(before.lastCompletedSyncMs, stopped.lastCompletedSyncMs)
        assertEquals(roots, f.await(f.submit { f.app.roots.retainedRoots() }))
        assertEquals(1, f.calls.count("stop"))
        assertEquals(0, f.engine.runs)
        assertEquals(0, f.engine.removals)
    }

    @Test fun callerStopNoticeRejectsMismatchedNativeBindingsWithoutRuntimeAction() = fixture { f ->
        val row = f.store.snapshot().single()
        val stopping = f.calls.cancelFromCaller()
        val owner = LocalProviderOwner(ACCOUNT, f.runtime.binding.providerGeneration)
        val request = JSONObject().put("operation", "cancel_managed_folder_sync")
            .put("operation_id", row.request.operationId.toJson()).put("expected_revision", row.request.revision)
        fun reply(record: ManagedSyncRequestRecord = stopping, provider: String = owner.providerGeneration) =
            JSONObject().put("result", "managed_folder_sync").put("provider_generation", provider).put("data", record.toJson()).toString()
        assertNull(managedCallerStopNotice(null, row.request.appId, request.toString(), reply()))
        assertNull(managedCallerStopNotice(owner, row.request.appId,
            JSONObject(request.toString()).put("operation", "get_managed_folder_sync").toString(), reply()))
        assertNull(managedCallerStopNotice(owner, row.request.appId, request.toString(),
            JSONObject().put("result", "error").toString()))
        assertThrows(IllegalStateException::class.java) {
            managedCallerStopNotice(owner, row.request.appId, request.toString(), reply(provider = "e".repeat(64)))
        }
        assertThrows(IllegalStateException::class.java) {
            managedCallerStopNotice(owner, "different.integration", request.toString(), reply())
        }
        val otherOperation = ManagedSyncOperationId(row.request.operationId.namespace, row.request.operationId.sequence + 1)
        assertThrows(IllegalStateException::class.java) {
            managedCallerStopNotice(owner, row.request.appId,
                JSONObject(request.toString()).put("operation_id", otherOperation.toJson()).toString(), reply())
        }
        assertThrows(IllegalStateException::class.java) {
            managedCallerStopNotice(owner.copy(accountId = "e".repeat(64)), row.request.appId, request.toString(), reply())
        }
        assertEquals(row, f.store.snapshot().single())
        assertEquals(0, f.calls.count("list"))
        assertEquals(0, f.calls.count("stop"))
        assertEquals(0, f.engine.runs)
        assertEquals(0, f.engine.removals)
    }

    @Test fun autonomousCallerStopCompletesAfterOrdinarySyncErrorWithoutRetryingSync() = fixture { f ->
        val before = f.recordPreviousSuccess()
        val roots = f.await(f.submit { f.app.roots.retainedRoots() })
        // Match the observed native admission denial: local metadata remains Approved,
        // but an external Cancel already changed the exact native request to Stopping.
        f.calls.cancelFromCaller()
        val run = f.await(f.submit { f.runtime.runAttachment(ID) })
        assertNotNull(run.syncError)
        assertNull(run.cleanupError)
        val failed = f.store.snapshot().single()
        assertEquals(ManagedLocalPhase.NeedsReview, failed.phase)
        assertNotNull(failed.lastSyncError)
        assertFalse(failed.lastSyncError!!.startsWith("Stop cleanup requires review:"))
        assertEquals(1, f.calls.count("begin"))
        assertFalse(f.calls.platformOwned)
        assertFalse(f.native.hasUncertainCommand())
        assertNull(f.store.cycle(ID))
        assertNull(f.store.pendingAcknowledgement(ID))
        assertEquals(0, f.calls.count("finish"))
        assertEquals(0, f.calls.count("acknowledge_cycle_completion"))
        assertEquals(0, f.engine.runs)
        f.await(f.submit { f.runtime.reconcileCallerStops(f.runtime.binding) })
        val stopped = f.store.snapshot().single()
        assertEquals(ManagedSyncStatus.Stopped, stopped.request.status)
        assertEquals(before.treeUri, stopped.treeUri)
        assertEquals(before.lastCompletedSyncMs, stopped.lastCompletedSyncMs)
        assertEquals(roots, f.await(f.submit { f.app.roots.retainedRoots() }))
        assertEquals(1, f.calls.count("stop"))
        assertEquals(1, f.calls.count("begin"))
        assertEquals(0, f.calls.count("finish"))
        assertEquals(0, f.calls.count("acknowledge_cycle_completion"))
        assertEquals(0, f.engine.runs)
        assertEquals(0, f.engine.recoveries)
        assertEquals(0, f.engine.removals)
    }

    @Test fun callerStopPreJoinMismatchRetainsLiveCycleWithoutMutatingItsSavedRow() = fixture { f ->
        val before = f.recordPreviousSuccess()
        val roots = f.await(f.submit { f.app.roots.retainedRoots() })
        val activity = f.runtime.activityFor(f.runtime.binding)
        f.engine.gated = true
        assertEquals(ManagedInitialSync.Started, f.await(f.submit { f.runtime.startApprovedAttachment(before) }))
        f.until { f.engine.entered.isCompleted }
        f.calls.cancelFromCaller("9".repeat(32))
        assertThrows(IllegalArgumentException::class.java) {
            f.await(f.submit { f.runtime.reconcileCallerStops(f.runtime.binding, before.request.appId, before.request.operationId) })
        }
        assertEquals(before, f.store.snapshot().single())
        assertEquals(roots, f.await(f.submit { f.app.roots.retainedRoots() }))
        assertNotNull(f.store.cycle(ID))
        assertTrue(activity.value!!.running)
        assertFalse(f.engine.cleanupEntered.isCompleted)
        assertEquals(0, f.calls.count("stop"))
        assertEquals(0, f.calls.count("finish"))
        assertEquals(0, f.engine.removals)
        // The original task remains retained; ordinary explicit retirement still joins it.
        val retirement = f.submit { f.runtime.retireAndAwait() }
        f.until { f.engine.cleanupEntered.isCompleted }
        assertFalse(retirement.isDone)
        f.engine.allowClose.complete(Unit)
        val closure = f.await(retirement)
        assertTrue(closure.joined)
        assertFalse(closure.errors.isEmpty()) // Original binding failure remains visible.
        assertFalse(activity.value!!.running)
        assertEquals(1, f.calls.count("finish"))
        assertEquals(0, f.calls.count("stop"))
        assertEquals(roots, f.await(f.submit { f.app.roots.retainedRoots() }))
        assertEquals(0, f.engine.removals)
    }

    @Test fun callerCancelThenRefreshAndRemoveUsesCurrentReceiptWithoutReplayingSync() = fixture { f ->
        val before = f.recordPreviousSuccess()
        val stopping = f.calls.cancelFromCaller()
        // The same reads used by the main Refresh do not join or remove local ownership.
        assertEquals(before, f.await(f.submit { f.runtime.folders() }).single())
        assertEquals(stopping, f.await(f.submit { f.runtime.requests() }).single())
        f.engine.allowRemoval = true
        f.engine.beforeRemove = {
            val current = f.store.snapshot().single()
            assertEquals(ManagedSyncStatus.Stopped, current.request.status)
            assertEquals(before.lastCompletedSyncMs, current.lastCompletedSyncMs)
            assertEquals(before.treeUri, current.treeUri)
        }
        f.await(f.submit { f.runtime.remove(ID) })
        assertEquals(stopping, f.calls.lastStopExpected)
        assertEquals(1, f.calls.count("stop"))
        assertEquals(1, f.engine.removals)
        assertEquals(0, f.engine.runs)
        assertTrue(f.store.snapshot().isEmpty())
        assertTrue(f.await(f.submit { f.app.roots.retainedRoots() }).isEmpty())
        assertTrue(f.events.indexOf("native:stop") < f.events.indexOf("engine:remove"))
    }

    @Test fun changedAttachmentCannotBeAdoptedBeforeStop() = fixture { f ->
        val before = f.recordPreviousSuccess()
        f.calls.cancelFromCaller("9".repeat(32))
        assertThrows(IllegalArgumentException::class.java) { f.await(f.submit { f.runtime.remove(ID) }) }
        assertEquals(0, f.calls.count("stop"))
        assertEquals(0, f.engine.removals)
        assertEquals(before, f.store.snapshot().single())
        assertFalse(f.native.hasUncertainCommand())
    }

    @Test fun requestChangeAfterRefreshStillFailsNativeStopWithoutRemovingLocalOwnership() = fixture { f ->
        val stopping = f.calls.cancelFromCaller()
        f.calls.changeBeforeStop = true
        assertThrows(ManagedCommandRejected::class.java) { f.await(f.submit { f.runtime.remove(ID) }) }
        assertEquals(stopping, f.calls.lastStopExpected)
        assertEquals(1, f.calls.count("stop"))
        assertEquals(0, f.engine.removals)
        assertEquals(stopping, f.store.snapshot().single().request)
        assertEquals(ManagedLocalPhase.Stopping, f.store.snapshot().single().phase)
        assertEquals(1, f.await(f.submit { f.app.roots.retainedRoots() }).size)
        assertFalse(f.native.hasUncertainCommand())
    }

    @Test fun activityIsBoundToTheRetainedTaskUntilActualCancellationCleanupCompletes() = fixture { f ->
        val row = f.store.snapshot().single()
        val activity = f.runtime.activityFor(f.runtime.binding)
        assertNull(activity.value)
        assertThrows(IllegalStateException::class.java) {
            f.runtime.activityFor(f.runtime.binding.copy(nonce = "9".repeat(32)))
        }
        f.engine.gated = true
        assertEquals(ManagedInitialSync.Started, f.await(f.submit { f.runtime.startApprovedAttachment(row) }))
        f.until { f.engine.entered.isCompleted }
        assertEquals(ID, activity.value!!.attachmentId)
        assertEquals(f.runtime.binding, activity.value!!.binding)
        assertNull(activity.value!!.progress)
        val originalCycle = activity.value!!.cycle
        f.engine.emitProgress(ManagedFolderRunProgress(1, 3))
        assertEquals(ManagedFolderRunProgress(1, 3), activity.value!!.progress)
        assertSame(originalCycle, activity.value!!.cycle)
        f.runtime.closeAdmission()
        assertTrue(activity.value!!.running)
        assertNull(activity.value!!.progress)
        f.engine.emitProgress(ManagedFolderRunProgress(2, 3))
        assertNull(activity.value!!.progress)
        val retire = f.submit { f.runtime.retireAndAwait() }
        f.until { f.engine.cleanupEntered.isCompleted }
        assertFalse(retire.isDone)
        assertNotNull(activity.value)
        f.engine.allowClose.complete(Unit)
        assertTrue(f.await(retire).joined)
        assertFalse(activity.value!!.running)
        f.engine.emitProgress(ManagedFolderRunProgress(3, 3))
        assertNull(activity.value!!.progress)
        assertFalse(activity.value!!.running)
    }

    @Test fun peerReportDoesNotGatePauseAndRetirementJoinsObservationAndCancellationWorker() = fixture { f ->
        val original = f.store.snapshot().single()
        val peer = PeerGate(f.events)
        f.calls.peerGate = peer
        try {
            val target = ManagedPeerTarget("8".repeat(64), "9".repeat(64), 7)
            val check = f.await(f.submit { f.runtime.startPeerCheck(original, target) })
            val report = f.submit { check.await() }
            f.until { peer.observeEntered.count == 0L }
            assertNotNull(f.native.peerReports().pendingQuery())
            assertFalse(report.isDone)

            f.await(f.submit { f.runtime.reconcileCallerStops(f.runtime.binding) })
            assertEquals(0, peer.cancellations.get())
            assertFalse(report.isDone)
            assertEquals(listOf(original), f.store.snapshot())

            // Pause uses the real data lane while the independent JNI observation is held.
            val paused = f.await(f.submit { f.runtime.pause(ID) })
            f.until { peer.cancelEntered.count == 0L }
            assertEquals(ManagedLocalPhase.Paused, paused.phase)
            assertEquals(ManagedSyncStatus.Paused, paused.request.status)
            assertEquals(original.version + 1, paused.version)
            assertEquals(original.attachmentId, paused.attachmentId)
            assertEquals(original.treeUri, paused.treeUri)
            assertEquals(original.localName, paused.localName)
            assertEquals(original.mode, paused.mode)
            assertEquals(original.request.intent, paused.request.intent)
            assertEquals(listOf(paused), f.store.snapshot())
            assertEquals(1, f.calls.count("pause"))
            assertEquals(0, f.engine.runs)
            assertNotNull(f.native.peerReports().pendingQuery())
            assertFalse(report.isDone)

            val retirement = f.submit { f.runtime.retireAndAwait() }
            assertFalse(retirement.isDone)
            assertEquals(0, f.calls.count("release"))
            peer.allowObserveReturn.countDown()
            f.until { f.events.contains("peer:observe-returned") }
            // A decoded native terminal result cannot replace the original Kotlin worker join.
            assertFalse(report.isDone)
            assertFalse(retirement.isDone)
            assertEquals(0, f.calls.count("release"))
            assertEquals(listOf(paused), f.store.snapshot())
            peer.allowCancelReturn.countDown()
            val observation = f.await(report)
            val closure = f.await(retirement)
            assertTrue(observation.terminal)
            assertNull("A report captured before Pause cannot be presented as current", observation.receipt)
            assertNotNull(observation.error)
            assertTrue(closure.joined)
            assertTrue(closure.nativeReleased)
            assertTrue(closure.foregroundReleased)
            assertTrue(closure.errors.isEmpty())
            assertEquals(listOf(paused), f.store.snapshot())
            assertNull(f.store.cycle(ID))
            assertNull(f.store.pendingAcknowledgement(ID))
            assertNull(f.native.peerReports().pendingQuery())
            assertEquals(1, peer.observations.get())
            assertEquals(1, peer.cancellations.get())
            assertEquals(0, peer.reconciliations.get())
            assertEquals(1, f.calls.count("release"))
            assertTrue(f.events.indexOf("peer:observe-returned") < f.events.indexOf("native:release"))
            assertTrue(f.events.indexOf("peer:cancel-returned") < f.events.indexOf("native:release"))
            assertFalse(f.events.contains("foreground:promote"))
        } finally {
            // Original tasks are joined by Fixture.close; neither Future is cancelled or discarded.
            peer.allowObserveReturn.countDown()
            peer.allowCancelReturn.countDown()
        }
    }

    @Test fun completedEngineObservationRequiresExactBindingAndReachesActualFinish() = fixture { f ->
        val row = f.store.snapshot().single()
        val receipt = f.calls.receipt
        val bundle = ManagedFolderRunBundle(row.request.appId, row.request.intent.descriptor.setId,
            "1".repeat(64), "2".repeat(64), "3".repeat(64))
        val completed = ManagedFolderRunCompletion(bundle, SyncMode.SendReceive, "a".repeat(64),
            6, 1, 2, 3, 4, 5, 6)
        val outcome = ManagedFolderEngineOutcome(null, null, completed)
        val expected = checkNotNull(managedRunCompletion(row, receipt, outcome, null, null))
        for (changed in listOf(
            receipt.copy(appId = "different.app"),
            receipt.copy(operationId = receipt.operationId.copy(sequence = receipt.operationId.sequence + 1)),
            receipt.copy(account = "9".repeat(64)),
            receipt.copy(approvalRevision = receipt.approvalRevision + 1),
            receipt.copy(attachmentId = "e".repeat(32)),
            receipt.copy(selectedMode = ManagedSyncMode.ReceiveOnly),
        )) assertNull(managedRunCompletion(row, changed, outcome, null, null))
        for (changed in listOf(
            completed.copy(bundle = bundle.copy(appId = "different.app")),
            completed.copy(bundle = bundle.copy(setId = "e".repeat(32))),
            completed.copy(bundle = bundle.copy(filesPublicKey = "4".repeat(64))),
            completed.copy(bundle = bundle.copy(manifestPublicKey = "4".repeat(64))),
            completed.copy(bundle = bundle.copy(entriesPublicKey = "4".repeat(64))),
            completed.copy(mode = SyncMode.ReceiveOnly),
            completed.copy(checkpointHex = "not a checkpoint"),
            completed.copy(logicalEntries = -1),
        )) assertNull(managedRunCompletion(row, receipt, outcome.copy(completed = changed), null, null))
        val failure = IOException("Owned observation rejection fixture")
        assertNull(managedRunCompletion(row, receipt, null, null, null))
        assertNull(managedRunCompletion(row, receipt, outcome.copy(completed = null), null, null))
        assertNull(managedRunCompletion(row, receipt, outcome.copy(syncError = failure), null, null))
        assertNull(managedRunCompletion(row, receipt, outcome.copy(cleanupError = failure), null, null))
        assertNull(managedRunCompletion(row, receipt, outcome, failure, null))
        assertNull(managedRunCompletion(row, receipt, outcome, null, failure))

        // Exercise the runtime's actual onClosed/Finish path, not just the DTO serializer.
        f.engine.completed = completed
        val result = f.await(f.submit { f.runtime.runAttachment(ID) })
        assertNull(result.syncError)
        assertNull(result.cleanupError)
        assertEquals(1, f.engine.runs)
        assertEquals(1, f.calls.count("finish"))
        val actual = JSONObject(checkNotNull(f.calls.lastFinishCompletion))
        val expectedJson = checkNotNull(expected.toJsonOrNull())
        assertEquals(expectedJson.keys().asSequence().toSet(), actual.keys().asSequence().toSet())
        assertEquals(completed.checkpointHex, actual.getString("checkpoint"))
        for (key in expectedJson.keys().asSequence().filter { it != "checkpoint" })
            assertEquals(expectedJson.getLong(key), actual.getLong(key))
        assertTrue(f.events.indexOf("engine:closed") < f.events.indexOf("native:finish"))
        assertNull(f.store.cycle(ID))
        assertNull(f.store.pendingAcknowledgement(ID))
        assertEquals(row.treeUri, f.store.snapshot().single().treeUri)
        assertEquals(row.request.intent, f.store.snapshot().single().request.intent)
    }

    @Test fun successfulTaskRecordsCompletionOnlyAfterEngineAcknowledgementAndForegroundClosure() = fixture { f ->
        val activity = f.runtime.activityFor(f.runtime.binding)
        f.engine.finishGate = CompletableDeferred()
        val startedAt = System.currentTimeMillis()
        f.beforeDemotion = {
            assertNull(f.store.snapshot().single().lastCompletedSyncMs)
            assertTrue(f.calls.acknowledged)
            assertTrue(f.events.contains("engine:closed"))
        }
        assertEquals(ManagedInitialSync.Started,
            f.await(f.submit { f.runtime.startApprovedAttachment(f.store.snapshot().single()) }))
        f.until { f.engine.entered.isCompleted }
        assertNotNull(activity.value)
        assertNull(f.store.snapshot().single().lastCompletedSyncMs)
        f.engine.finishGate!!.complete(Unit)
        f.until { activity.value?.running == false }
        assertEquals(1, f.calls.count("finish"))
        assertTrue(f.events.contains("foreground:release"))
        assertNull(f.store.cycle(ID))
        assertNull(f.store.pendingAcknowledgement(ID))
        val completedAt = checkNotNull(f.store.snapshot().single().lastCompletedSyncMs)
        assertTrue(completedAt in startedAt..System.currentTimeMillis())
    }

    @Test fun resumePreservesLastSuccessAndDoesNotRunAnotherCycle() = fixture { f ->
        val before = f.recordPreviousSuccess()
        assertEquals(before.lastCompletedSyncMs, f.await(f.submit { f.runtime.pause(ID) }).lastCompletedSyncMs)
        val resumed = f.await(f.submit { f.runtime.resume(ID) })
        assertEquals(before.lastCompletedSyncMs, resumed.lastCompletedSyncMs)
        assertNull(resumed.lastSyncError)
        assertEquals(0, f.engine.runs)
        assertEquals(resumed, f.store.snapshot().single())
    }

    @Test fun completedCycleCannotOverwriteAReplacedAttachmentRevision() = fixture { f ->
        val before = f.recordPreviousSuccess()
        f.engine.finishGate = CompletableDeferred()
        val running = f.submit { f.runtime.runAttachment(ID) }
        f.until { f.engine.entered.isCompleted }
        val replacement = before.copy(version = before.version + 1, lastSyncError = "Newer local review")
        f.store.update(before, replacement)
        f.engine.finishGate!!.complete(Unit)
        assertNotNull(f.await(running).cleanupError)
        assertEquals(replacement, f.store.snapshot().single())
    }

    @Test fun failedSyncPreservesPreviousCompletedTimestamp() = fixture { f ->
        val before = f.recordPreviousSuccess()
        f.engine.failure = IOException("Synthetic subsequent receive failure")
        assertNotNull(f.await(f.submit { f.runtime.runAttachment(ID) }).syncError)
        val after = f.store.snapshot().single()
        assertEquals(before.lastCompletedSyncMs, after.lastCompletedSyncMs)
        assertEquals(ManagedLocalPhase.NeedsReview, after.phase)
    }

    @Test fun firstCycleIsRetainedAndBusyCallersCannotCancelIt() = fixture { f ->
        val row = f.store.snapshot().single()
        f.engine.gated = true
        assertEquals(ManagedInitialSync.Started, f.await(f.submit { f.runtime.startApprovedAttachment(row) }))
        f.until { f.engine.entered.isCompleted }
        assertEquals(ManagedInitialSync.DeferredBusy, f.await(f.submit { f.runtime.startApprovedAttachment(row) }))
        assertNull(f.await(f.submit { f.runtime.runScheduledAttachment(ID) }))
        assertThrows(IllegalStateException::class.java) { f.await(f.submit { f.runtime.runAttachment(ID) }) }
        assertFalse(f.engine.cleanupEntered.isCompleted)
        assertEquals(1, f.engine.runs)
        val retire = f.submit { f.runtime.retireAndAwait() }
        f.until { f.engine.cleanupEntered.isCompleted }
        assertFalse(retire.isDone)
        f.engine.allowClose.complete(Unit)
        assertTrue(f.await(retire).joined)
        assertTrue(f.events.indexOf("engine:closed") < f.events.indexOf("native:finish"))
        assertTrue(f.events.indexOf("foreground:release") < f.events.indexOf("native:release"))
    }

    @Test fun firstCyclePersistsFailureWithoutAnAwaitingActivityAndDoesNotAutomaticallyRetry() = fixture { f ->
        val row = f.store.snapshot().single()
        f.engine.failure = IOException("Synthetic first receive failure")
        assertEquals(ManagedInitialSync.Started, f.await(f.submit { f.runtime.startApprovedAttachment(row) }))
        f.until { f.store.snapshot().single().phase == ManagedLocalPhase.NeedsReview }
        assertTrue(f.store.snapshot().single().lastSyncError!!.contains("Synthetic first receive failure"))
        assertNull(f.store.snapshot().single().lastCompletedSyncMs)
        assertNull(f.await(f.submit { f.runtime.runScheduledAttachment(ID) }))
        // The persisted failure can be observed just before the retained task completes.
        val next = f.await(f.submit { f.runtime.startApprovedAttachment(row) })
        assertTrue(next == ManagedInitialSync.ObservedChanged || next == ManagedInitialSync.DeferredBusy)
        assertEquals(1, f.engine.runs)
        assertNull(f.store.cycle(ID))
        assertNull(f.store.pendingAcknowledgement(ID))
    }

    @Test fun firstCycleCannotStartAfterOwnerAdmissionCloses() = fixture { f ->
        val row = f.store.snapshot().single()
        f.runtime.closeAdmission()
        assertThrows(IllegalStateException::class.java) { f.await(f.submit { f.runtime.startApprovedAttachment(row) }) }
        assertEquals(0, f.engine.runs)
        assertEquals(0, f.calls.count("begin"))
    }

    class Host : Application(), SyncFeatureHost {
        var ownedRoot: File? = null
        internal lateinit var roots: ManagedRootBackend
        override fun getNoBackupFilesDir(): File = ownedRoot ?: super.getNoBackupFilesDir()
        override val syncRootReservations: SyncRootReservationBackend get() = roots
        override val syncProviderTransport = SyncProviderTransport { _, _ -> error("No untyped Provider request belongs in this fixture") }
    }

    @Test fun folderAccessCannotDispatchAfterRuntimeAdmissionCloses() = fixture { f ->
        val row = f.store.snapshot().single()
        var calls = 0
        f.runtime.closeAdmission()
        assertThrows(IllegalStateException::class.java) {
            f.await(f.submit { f.runtime.withFolderAccess(row) { calls++ } })
        }
        assertEquals(0, calls)
    }

    @Test fun folderAccessDoesNotOverlapAnOwnedEngineCycle() = fixture { f ->
        val row = f.store.snapshot().single()
        f.engine.gated = true
        val run = f.submit { f.runtime.runAttachment(ID) }
        f.until { f.engine.entered.isCompleted }
        var calls = 0
        assertThrows(IllegalStateException::class.java) {
            f.await(f.submit { f.runtime.withFolderAccess(row) { calls++ } })
        }
        assertEquals(0, calls)
        assertFalse(run.isDone)
        f.engine.allowClose.complete(Unit)
        f.await(f.submit { f.runtime.retireAndAwait() })
        assertThrows(CancellationException::class.java) { f.await(run) }
    }

    @Test fun retirementWaitsForActualEngineClosureAndForegroundDemotionBeforeNativeRelease() = fixture { f ->
        f.engine.gated = true
        val run = f.submit { f.runtime.runAttachment(ID) }
        f.until { f.engine.entered.isCompleted }
        val retire = f.submit { f.runtime.retireAndAwait() }
        f.until { f.engine.cleanupEntered.isCompleted }
        assertFalse(retire.isDone)
        assertFalse(run.isDone)
        assertFalse(f.events.contains("native:finish"))
        assertFalse(f.events.contains("foreground:release"))
        f.engine.allowClose.complete(Unit)
        val closure = f.await(retire)
        assertThrows(CancellationException::class.java) { f.await(run) }
        assertTrue(closure.joined)
        assertTrue(closure.nativeReleased)
        assertTrue(closure.foregroundReleased)
        assertTrue(f.events.indexOf("engine:closed") < f.events.indexOf("native:finish"))
        assertTrue(f.events.indexOf("native:finish") < f.events.indexOf("foreground:release"))
        assertTrue(f.events.indexOf("foreground:release") < f.events.indexOf("native:release"))
        assertNull(f.store.cycle(ID))
        assertNull(f.store.pendingAcknowledgement(ID))
    }

    @Test fun lostFinishReplyRetainsCycleThenReconcilesExactInvocationWithoutRunningAgain() = fixture { f ->
        val before = f.recordPreviousSuccess()
        f.calls.loseReply = "finish"
        val result = f.await(f.submit { f.runtime.runAttachment(ID) })
        assertNotNull(result.cleanupError)
        assertEquals(before.lastCompletedSyncMs, f.store.snapshot().single().lastCompletedSyncMs)
        assertEquals(f.calls.receipt, f.store.cycle(ID))
        assertEquals("finish", f.native.pendingCommand())
        assertEquals(f.calls.receipt.nonce, f.native.pendingCycleNonce())
        assertNull(f.native.pendingExpectedRecord())
        assertEquals(1, f.calls.count("finish"))
        f.await(f.submit { f.runtime.recover(ID) })
        assertFalse(f.native.hasUncertainCommand())
        assertNull(f.store.cycle(ID))
        assertNull(f.store.pendingAcknowledgement(ID))
        assertEquals(1, f.calls.count("finish"))
        assertEquals(1, f.engine.runs)
        assertEquals(0, f.engine.recoveries)
        assertEquals(before.lastCompletedSyncMs, f.store.snapshot().single().lastCompletedSyncMs)
    }

    @Test fun wrongFolderRecoveryCannotConsumeAnotherFoldersUncertainBegin() = fixture { f ->
        val otherId = "e".repeat(32)
        val other = pending().let { base ->
            val record = base.request.toJson().apply { getJSONObject("operation_id").put("sequence", 2) }
            base.copy(attachmentId = otherId, request = ManagedSyncRequestRecord.fromJson(record),
                treeUri = "content://managed.runtime.fixture/tree/other")
        }
        f.store.reserve(other)
        f.calls.loseReply = "begin"
        val result = f.await(f.submit { f.runtime.runAttachment(ID) })
        assertNotNull(result.cleanupError)
        assertEquals("begin", f.native.pendingCommand())
        assertEquals(ID, f.native.pendingAttachmentId())
        assertEquals(1L, f.native.pendingExpectedRecord()?.operationId?.sequence)
        assertThrows(IllegalStateException::class.java) { f.await(f.submit { f.runtime.recover(otherId) }) }
        assertEquals("begin", f.native.pendingCommand())
        assertTrue(f.calls.platformOwned)
        f.await(f.submit { f.runtime.recover(ID) })
        assertEquals(1, f.calls.count("begin"))
        assertEquals(1, f.calls.count("finish"))
        assertEquals(0, f.engine.runs)
        assertNull(f.store.cycle(ID))
        assertNull(f.store.pendingAcknowledgement(ID))
        assertEquals(other, f.store.snapshot().single { it.attachmentId == otherId })
    }

    @Test fun lostAcknowledgementReplyKeepsDurableDebtAndUsesRetainedAcknowledgedProof() = fixture { f ->
        val before = f.recordPreviousSuccess()
        f.calls.loseReply = "acknowledge_cycle_completion"
        val result = f.await(f.submit { f.runtime.runAttachment(ID) })
        assertNotNull(result.cleanupError)
        assertEquals(before.lastCompletedSyncMs, f.store.snapshot().single().lastCompletedSyncMs)
        assertNull(f.store.cycle(ID))
        assertEquals(f.calls.receipt, f.store.pendingAcknowledgement(ID))
        assertEquals("acknowledge_cycle_completion", f.native.pendingCommand())
        assertEquals(ID, f.native.pendingAttachmentId())
        assertEquals(f.calls.receipt.nonce, f.native.pendingCycleNonce())
        assertTrue(f.calls.acknowledged)
        f.await(f.submit { f.runtime.recover(ID) })
        assertNull(f.store.pendingAcknowledgement(ID))
        assertEquals(1, f.calls.count("acknowledge_cycle_completion"))
        assertEquals(1, f.calls.count("finish"))
        assertEquals(1, f.engine.runs)
        f.calls.loseReply = "release"
        assertEquals(before.lastCompletedSyncMs, f.store.snapshot().single().lastCompletedSyncMs)
        val uncertainClose = f.await(f.submit { f.runtime.retireAndAwait() })
        assertTrue(uncertainClose.joined)
        assertFalse(uncertainClose.nativeReleased)
        assertEquals("release", f.native.pendingCommand())
        assertThrows(IllegalStateException::class.java) { f.await(f.submit { f.runtime.recover(ID) }) }
        assertEquals("release", f.native.pendingCommand())
        val resolvedClose = f.await(f.submit { f.runtime.retryRetirementAndAwait() })
        assertTrue(resolvedClose.nativeReleased)
        assertEquals(1, f.calls.count("release"))
        assertNull(f.native.pendingCommand())
    }

    @Test fun lostLocalAcknowledgementCommitReturnPreservesDebtForExplicitRecovery() = fixture { f ->
        val injected = AtomicBoolean(false)
        f.store.afterCommitForTest = {
            if (f.store.pendingAcknowledgement(ID) != null && injected.compareAndSet(false, true)) {
                throw IOException("Local acknowledgement committed but its return was lost")
            }
        }
        val result = f.await(f.submit { f.runtime.runAttachment(ID) })
        assertTrue(injected.get())
        assertNotNull(result.cleanupError)
        assertNull(f.store.cycle(ID))
        assertEquals(f.calls.receipt, f.store.pendingAcknowledgement(ID))
        assertEquals(0, f.calls.count("acknowledge_cycle_completion"))
        f.store.afterCommitForTest = null
        f.await(f.submit { f.runtime.recover(ID) })
        assertNull(f.store.pendingAcknowledgement(ID))
        assertEquals(1, f.calls.count("finish"))
        assertEquals(1, f.engine.runs)
    }

    @Test fun interveningRequestRefreshCannotMakeRecoveryFinishAnAlreadyConsumedPlatformOwner() = fixture { f ->
        f.calls.rejectFinishOnce = true
        val result = f.await(f.submit { f.runtime.runAttachment(ID) })
        assertNotNull(result.cleanupError)
        assertFalse(f.calls.platformOwned)
        assertEquals(f.calls.receipt, f.store.cycle(ID))
        f.await(f.submit { f.runtime.requests() })
        assertEquals("list", f.native.lastReceipt()?.command)
        f.await(f.submit { f.runtime.recover(ID) })
        assertEquals(2, f.calls.count("finish")) // Original finish and the actual cleanup recovery finish.
        assertEquals(1, f.calls.count("recover"))
        assertEquals(1, f.engine.runs)
        assertEquals(1, f.engine.recoveries)
        assertNull(f.store.cycle(ID))
        assertNull(f.store.pendingAcknowledgement(ID))
    }

    @Test fun foregroundDemotionFailureIsNotReportedAsCleanAccountRetirement() = fixture { f ->
        val before = f.recordPreviousSuccess()
        f.failDemotion = true
        val result = f.await(f.submit { f.runtime.runAttachment(ID) })
        assertNotNull(result.cleanupError)
        assertEquals(before.lastCompletedSyncMs, f.store.snapshot().single().lastCompletedSyncMs)
        assertFalse(f.foreground.isActive())
        val closure = f.await(f.submit { f.runtime.retireAndAwait() })
        assertTrue(closure.joined)
        assertTrue(closure.nativeReleased)
        assertFalse(closure.foregroundReleased)
        assertTrue(closure.errors.any { it.contains("Synthetic foreground demotion failure") })
        assertTrue(f.events.contains("foreground:invalidated"))
    }

    /** Independent blocking JNI calls: no shared data-command monitor and no fabricated worker join. */
    private class PeerGate(private val events: MutableList<String>) {
        val observeEntered = CountDownLatch(1)
        val cancelEntered = CountDownLatch(1)
        val allowObserveReturn = CountDownLatch(1)
        val allowCancelReturn = CountDownLatch(1)
        val observations = java.util.concurrent.atomic.AtomicInteger()
        val cancellations = java.util.concurrent.atomic.AtomicInteger()
        val reconciliations = java.util.concurrent.atomic.AtomicInteger()
        fun invoke(invocation: String): String {
            val request = JSONObject(invocation)
            val query = request.getJSONObject("query")
            val status = when (request.getString("operation")) {
                "observe" -> {
                    observations.incrementAndGet()
                    events += "peer:observe-entered"
                    observeEntered.countDown()
                    check(allowObserveReturn.await(10, TimeUnit.SECONDS)) { "Original peer observation was not released" }
                    events += "peer:observe-returned"
                    "reported_completed"
                }
                "cancel" -> {
                    cancellations.incrementAndGet()
                    events += "peer:cancel-entered"
                    cancelEntered.countDown()
                    check(allowCancelReturn.await(10, TimeUnit.SECONDS)) { "Original peer cancellation worker was not released" }
                    events += "peer:cancel-returned"
                    "pending"
                }
                "reconcile" -> {
                    reconciliations.incrementAndGet()
                    error("This fixture requires the original terminal observation, not reconciliation")
                }
                else -> error("Unexpected peer report operation")
            }
            return JSONObject().put("query", query).put("status", status).put("receipt_age_ms", 0)
                .apply { if (status == "reported_completed") {
                    put("age_at_peer_snapshot_ms", 12).put("query_elapsed_ms", 3)
                    put("counts", JSONObject().put("uploaded", 1).put("downloaded", 2)
                        .put("deleted_local", 0).put("deleted_remote", 0).put("conflicts", 0).put("preserved_local", 0))
                } }.toString()
        }
    }

    private class Engine(private val events: MutableList<String>) : ManagedEngineRunner {
        @Volatile var completed: ManagedFolderRunCompletion? = null
        var finishGate: CompletableDeferred<Unit>? = null
        @Volatile var failure: Throwable? = null
        @Volatile var gated = false
        @Volatile var runs = 0
        @Volatile var recoveries = 0
        @Volatile var allowRemoval = false
        @Volatile var removals = 0
        var beforeRemove: (() -> Unit)? = null
        private lateinit var progressObserver: (ManagedFolderRunProgress?) -> Unit
        fun emitProgress(progress: ManagedFolderRunProgress) = progressObserver(progress)
        val entered = CompletableDeferred<Unit>()
        val cleanupEntered = CompletableDeferred<Unit>()
        val allowClose = CompletableDeferred<Unit>()
        override suspend fun run(context: Context, binding: ManagedFolderEngineBinding, transport: SyncProviderTransport,
            onProgress: (ManagedFolderRunProgress?) -> Unit, onClosed: (ManagedFolderEngineOutcome) -> Unit): ManagedFolderEngineOutcome {
            runs++
            progressObserver = onProgress
            events += "engine:entered"
            entered.complete(Unit)
            try { finishGate?.await(); if (gated) awaitCancellation() }
            finally { withContext(NonCancellable) {
                cleanupEntered.complete(Unit)
                if (gated) allowClose.await()
                events += "engine:closed"
                onClosed(ManagedFolderEngineOutcome(failure, null, completed))
            } }
            return ManagedFolderEngineOutcome(failure, null, completed)
        }
        override suspend fun recover(context: Context, binding: ManagedFolderEngineBinding, admit: () -> Unit,
            onClosed: (ManagedFolderEngineOutcome) -> Unit): ManagedFolderEngineOutcome {
            recoveries++
            admit()
            return ManagedFolderEngineOutcome(null, null).also(onClosed)
        }
        override suspend fun remove(context: Context, binding: ManagedFolderEngineBinding,
            onClosed: (ManagedFolderEngineOutcome) -> Unit): ManagedFolderEngineOutcome {
            check(allowRemoval) { "This lifecycle case did not admit folder removal" }
            beforeRemove?.invoke()
            removals++
            events += "engine:remove"
            return ManagedFolderEngineOutcome(null, null).also(onClosed)
        }
    }

    private class Native(private var record: ManagedSyncRequestRecord, private val events: MutableList<String>) : ManagedNativeCalls {
        @Volatile var peerGate: PeerGate? = null
        @Volatile var lastFinishCompletion: String? = null
        override fun peer(invocation: String): String = checkNotNull(peerGate).invoke(invocation)
        val receipt = ManagedCycleReceipt(record.appId, record.operationId, ACCOUNT, record.revision,
            ManagedSyncMode.SendReceive, ID, INSTANCE, "f".repeat(32))
        private val cached = mutableMapOf<Long, Pair<String, String>>()
        private val commands = CopyOnWriteArrayList<String>()
        @Volatile var loseReply: String? = null
        @Volatile var rejectFinishOnce = false
        @Volatile var platformOwned = false
        @Volatile var acknowledged = false
        @Volatile var changeBeforeStop = false
        @Volatile var lastStopExpected: ManagedSyncRequestRecord? = null
        private var completion = false
        private var durableCycle = false
        @Synchronized fun cancelFromCaller(attachmentId: String = ID): ManagedSyncRequestRecord {
            record = ManagedSyncRequestRecord.fromJson(record.toJson().put("revision", record.revision + 1)
                .put("status", "stopping").put("attachment_id", attachmentId))
            return record
        }
        fun count(command: String) = commands.count { it == command }
        override fun open(binding: String): String = JSONObject().put("binding", JSONObject(binding))
            .put("provider_instance", INSTANCE).put("closed", false).toString()
        @Synchronized override fun invoke(invocation: String): String {
            val request = JSONObject(invocation)
            val sequence = request.getLong("sequence")
            cached[sequence]?.let { (original, reply) -> assertEquals(original, invocation); return reply }
            val action = request.getJSONObject("action")
            val command = action.getString("command")
            commands += command
            events += "native:$command"
            var error: String? = null
            val data = when (command) {
                "list" -> JSONObject().put("records", JSONArray().put(record.toJson()))
                "stop" -> {
                    val expected = ManagedSyncRequestRecord.fromJson(action.getJSONObject("expected"))
                    lastStopExpected = expected
                    if (changeBeforeStop) {
                        changeBeforeStop = false
                        record = ManagedSyncRequestRecord.fromJson(record.toJson().put("revision", record.revision + 1))
                    }
                    if (record != expected) error = "request changed before Stop"
                    else {
                        // Acknowledged completion history is retained but no longer blocks Stop.
                        check(!platformOwned && !durableCycle && (!completion || acknowledged))
                        record = ManagedSyncRequestRecord.fromJson(record.toJson().put("revision", record.revision + 1)
                            .put("status", "stopped"))
                    }
                    JSONObject().put("record", record.toJson())
                }
                "pause", "resume" -> {
                    assertEquals(record, ManagedSyncRequestRecord.fromJson(action.getJSONObject("expected")))
                    check(!platformOwned && !durableCycle && !completion)
                    record = ManagedSyncRequestRecord.fromJson(record.toJson().put("revision", record.revision + 1)
                        .put("status", if (command == "pause") "paused" else "approved"))
                    JSONObject().put("record", record.toJson())
                }
                "begin" -> {
                    // Native admission rejects a known non-Approved request before allocating a cycle.
                    if (record.status != ManagedSyncStatus.Approved) error = "The managed request is not approved"
                    else {
                        check(!platformOwned && !durableCycle && !completion)
                        platformOwned = true; durableCycle = true
                    }
                    JSONObject().put("receipt", receipt.toJson())
                }
                "finish" -> {
                    lastFinishCompletion = action.optJSONObject("completion")?.toString()
                    if (!platformOwned) error = "No platform owner remains"
                    else {
                        platformOwned = false
                        if (rejectFinishOnce) { rejectFinishOnce = false; error = "Synthetic durable finish failure" }
                        else { durableCycle = false; completion = true }
                    }
                    JSONObject().put("finished", error == null)
                }
                "completed_cycle" -> {
                    check(!platformOwned)
                    JSONObject().put("completion", if (completion) JSONObject().put("receipt", receipt.toJson())
                        .put("acknowledged", acknowledged) else JSONObject.NULL)
                }
                "acknowledge_cycle_completion" -> {
                    check(!platformOwned && completion)
                    assertEquals(receipt, ManagedCycleReceipt.fromJson(action.getJSONObject("receipt")))
                    acknowledged = true
                    JSONObject().put("acknowledged", true)
                }
                "recovery_receipt" -> {
                    check(!platformOwned)
                    JSONObject().put("receipt", if (durableCycle) receipt.toJson() else JSONObject.NULL)
                }
                "recover" -> {
                    check(!platformOwned && durableCycle)
                    platformOwned = true
                    JSONObject().put("receipt", receipt.toJson())
                }
                "validate_recovery" -> {
                    check(platformOwned && durableCycle)
                    JSONObject().put("approval", record.toJson()).put("provider_instance", INSTANCE).put("receipt", receipt.toJson())
                }
                "release" -> { check(!platformOwned); JSONObject().put("released", true) }
                else -> error("Unexpected typed command: $command")
            }
            val reply = JSONObject().put("binding", request.getJSONObject("binding")).put("sequence", sequence)
                .put("provider_instance", INSTANCE).put("ok", error == null)
                .apply { if (error == null) put("data", data) else put("error", error) }.toString()
            cached[sequence] = invocation to reply
            if (loseReply == command) { loseReply = null; throw IOException("Synthetic lost $command reply") }
            return reply
        }
    }

    private class Fixture : AutoCloseable {
        val events = CopyOnWriteArrayList<String>()
        val app: Host = RuntimeEnvironment.getApplication() as Host
        val store: ManagedAttachmentStore
        val calls: Native
        val native: NativeManagedSync
        val engine = Engine(events)
        @Volatile var failDemotion = false
        @Volatile var beforeDemotion: (() -> Unit)? = null
        val foreground = TransferForegroundSession(
            promoteDataSync = { events += "foreground:promote" },
            returnToMessaging = {
                beforeDemotion?.invoke()
                events += "foreground:release"
                check(!failDemotion) { "Synthetic foreground demotion failure" }
            },
            invalidated = { _, _ -> events += "foreground:invalidated" },
        )
        val runtime: ManagedSyncRuntime
        private val threads = CopyOnWriteArrayList<Thread>()
        private val workers = Executors.newFixedThreadPool(2) { task ->
            Thread(task, "ManagedSyncRuntime-test").also(threads::add)
        }
        private val tasks = CopyOnWriteArrayList<Future<*>>()
        init {
            app.ownedRoot = File(app.noBackupFilesDir, "runtime-${UUID.randomUUID()}").also { check(it.mkdir()) }
            app.getSharedPreferences("sync", Context.MODE_PRIVATE).edit().clear().commit()
            app.roots = ManagedRootBackend(app)
            store = ManagedAttachmentStore.open(app)
            app.roots.initialize(store)
            val pending = pending()
            store.reserve(pending)
            val active = pending.copy(request = ManagedSyncRequestRecord.fromJson(pending.request.toJson()
                .put("revision", 1).put("status", "approved").put("attachment_id", ID).put("selected_mode", "send_receive")),
                phase = ManagedLocalPhase.Active, version = 2)
            store.update(pending, active)
            calls = Native(active.request, events)
            native = await(submit { NativeManagedSync.open(ManagedNativeBinding(ACCOUNT, 7, "c".repeat(64), "1".repeat(32)), calls) })
            runtime = ManagedSyncRuntime(app, store, app.roots, native, foreground, engine)
        }
        fun recordPreviousSuccess(): ManagedAttachment {
            val row = store.snapshot().single()
            return row.copy(version = row.version + 1, lastCompletedSyncMs = 1_700_000_000_000L).also { store.update(row, it) }
        }
        fun <T> submit(action: suspend () -> T): Future<T> = workers.submit(Callable { runBlocking { action() } })
            .also { tasks += it }
        fun until(predicate: () -> Boolean) {
            val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
            while (!predicate()) {
                shadowOf(Looper.getMainLooper()).idle()
                check(System.nanoTime() < deadline) { "Owned lifecycle fixture did not reach its bounded checkpoint" }
                LockSupport.parkNanos(TimeUnit.MILLISECONDS.toNanos(1))
            }
        }
        fun <T> await(future: Future<T>): T {
            until { future.isDone }
            return try { future.get(1, TimeUnit.SECONDS) }
            catch (failure: ExecutionException) { throw checkNotNull(failure.cause) }
        }
        override fun close() {
            store.afterCommitForTest = null
            engine.allowClose.complete(Unit)
            try {
                // Existing tasks are joined, never cancelled through a Future that could conceal a running actor.
                await(submit { runtime.retireAndAwait() })
                tasks.toList().forEach { until { it.isDone } }
            } finally {
                workers.shutdown()
                until { workers.isTerminated }
                assertTrue(workers.awaitTermination(1, TimeUnit.SECONDS))
                threads.forEach { it.join(1_000); assertFalse(it.isAlive) }
            }
            // SQLite and its lifetime lock stay process-owned, exactly as in the existing store tests.
        }
    }

    private fun fixture(action: (Fixture) -> Unit) = Fixture().use(action)
    companion object {
        private val ACCOUNT = "a".repeat(64)
        private val ID = "d".repeat(32)
        private val INSTANCE = "1".repeat(32)
        private fun pending(): ManagedAttachment {
            val app = "example.extension"
            val set = "c".repeat(32)
            val bundle = JSONArray()
            listOf("files" to "hyperdrive", "manifest" to "key_value", "entries" to "append_only_log").forEachIndexed { index, (suffix, kind) ->
                bundle.put(JSONObject().put("key", JSONObject().put("app_id", app).put("resource_id", "sync/$set/$suffix"))
                    .put("display_name", suffix).put("kind", kind).put("public_key", (index + 1).toString().repeat(64))
                    .put("metadata", JSONObject().put("centeralsync.set_id", set).put("centeralsync.alpha", "true").put("centeralsync.name", "Extension")))
            }
            val intent = JSONObject().put("expected_account", ACCOUNT).put("expected_bundle", bundle)
                .put("descriptor", JSONObject().put("kind", "centeral_sync_v1")
                    .put("descriptor", JSONObject().put("set_id", set).put("name", "Extension")))
                .put("suggested_name", "Extension data")
            val request = ManagedSyncRequestRecord.fromJson(JSONObject().put("app_id", app)
                .put("operation_id", JSONObject().put("namespace", "b".repeat(32)).put("sequence", 1))
                .put("intent", intent).put("revision", 0).put("status", "pending")
                .put("attachment_id", JSONObject.NULL).put("selected_mode", JSONObject.NULL))
            return ManagedAttachment(ID, request, "content://managed.runtime.fixture/tree/owned", "Owned extension data",
                ManagedSyncMode.SendReceive, ManagedLocalPhase.ApprovalPending, 1)
        }
    }
}
