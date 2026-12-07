package com.smallthingz.centeral.transfer

import android.app.Activity
import android.app.Application
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Bundle
import android.os.Looper
import androidx.activity.ComponentActivity
import java.util.concurrent.CompletableFuture
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.LooperMode

/** Actual UI owner/registry and process gate; fake actions issue no native calls or file reads. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, manifest = Config.NONE)
@LooperMode(LooperMode.Mode.PAUSED)
class SharedFileActivityTest {
    class GrantActivity : ComponentActivity() {
        var readable = true
        var unreadableUri: Uri? = null
        override fun checkUriPermission(uri: Uri, pid: Int, uid: Int, modeFlags: Int): Int =
            if (readable && uri != unreadableUri && (uri == SOURCE || uri == SECOND_SOURCE) && modeFlags == Intent.FLAG_GRANT_READ_URI_PERMISSION)
                PackageManager.PERMISSION_GRANTED else PackageManager.PERMISSION_DENIED
    }
    private class Actions : SharedFileActions {
        var current: TransferOwner? = OWNER
        var ready = true
        var retiring = false
        var lookup = CompletableFuture.completedFuture(listOf(PEER))
        var sendResult = CompletableFuture<String>()
        var entries = emptyList<TransferView>()
        var throwSend = false
        var rejectSend = false
        val sends = mutableListOf<List<Any>>()
        var recipientCalls = 0
        var destinationCalls = 0
        var destination = CompletableFuture<TransferDestinationRequest>()
        var abandonment = CompletableFuture<Unit>()
        val abandons = mutableListOf<Pair<TransferOwner, String>>()
        var destinationsAccepted = 0
        override fun snapshot() = TransferRuntimeSnapshot(current?.let {
            TransferSnapshot(it, entries, null, false, ready,
                if (ready) null else TransferStartBlock.ActiveTransfer)
        }, false, retiring, null)
        override fun recipients(owner: TransferOwner): CompletableFuture<List<TransferRecipient>> {
            recipientCalls++
            check(owner == current); return lookup
        }
        override fun send(owner: TransferOwner, uri: Uri, flags: Int, recipient: TransferRecipient): CompletableFuture<String> {
            sends += listOf(owner, uri, flags, recipient)
            if (rejectSend) throw java.util.concurrent.RejectedExecutionException("owned unadmitted fixture action")
            if (throwSend) throw IllegalStateException("owned synchronous fixture failure")
            return sendResult
        }
        override fun chooseDestination(owner: TransferOwner, session: String): CompletableFuture<TransferDestinationRequest> {
            destinationCalls++
            return destination
        }
        override fun destinationResult(owner: TransferOwner, token: String, uri: Uri?, flags: Int): CompletableFuture<Unit> {
            destinationsAccepted++; return CompletableFuture.completedFuture(Unit)
        }
        override fun abandonDestination(owner: TransferOwner, token: String): CompletableFuture<Unit> {
            abandons += owner to token; return abandonment
        }
    }
    private class Fixture : AutoCloseable {
        val controller = Robolectric.buildActivity(GrantActivity::class.java).create().start().resume()
        val inbox = SharedFileInbox()
        val owner = inbox.createOwner(controller.get().taskId)
        val actions = Actions()
        val ui = SharedFileActivity(controller.get(), owner, null, actions, inbox)
        fun import(): String {
            ui.receive(Intent(Intent.ACTION_SEND).setType("application/octet-stream")
                .putExtra(Intent.EXTRA_STREAM, SOURCE).addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION))
            return checkNotNull(inbox.snapshot(owner).slot).id
        }
        fun importMultiple(): String {
            ui.receive(Intent(Intent.ACTION_SEND_MULTIPLE).setType("image/*")
                .putParcelableArrayListExtra(Intent.EXTRA_STREAM, arrayListOf(SOURCE, SECOND_SOURCE))
                .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION))
            return checkNotNull(inbox.snapshot(owner).slot).id
        }
        fun select(id: String) = inbox.selectRecipient(owner, id, OWNER, PEER, setOf(PEER))
        override fun close() {
            controller.get().finish()
            ui.finish(); ui.destroy()
            controller.pause().stop().destroy()
        }
    }
    private fun drain() { shadowOf(Looper.getMainLooper()).idle() }

    @Test fun intentReviewRequiresExplicitRecipientAndConsumesExactlyOneSend() = Fixture().use { f ->
        assertTrue(f.controller.get().taskId >= 0)
        assertEquals(f.controller.get().taskId, f.owner.taskId)
        f.ui.receive(Intent(Intent.ACTION_MAIN))
        assertNull(f.inbox.snapshot(f.owner).slot)
        assertEquals(0, f.actions.recipientCalls)
        assertEquals(0, f.actions.destinationCalls)
        assertTrue(f.actions.sends.isEmpty())
        assertNull(shadowOf(f.controller.get()).nextStartedActivityForResult)
        val id = f.import()
        assertTrue(f.actions.sends.isEmpty())
        val missingSelection = f.ui.sendShared(id)
        drain()
        assertTrue(missingSelection.isCompletedExceptionally)
        assertTrue(f.actions.sends.isEmpty())
        f.select(id)
        val original = f.ui.sendShared(id)
        drain()
        assertFalse(original.isDone)
        assertEquals(SharedFilePhase.Dispatching, f.inbox.snapshot(f.owner).slot?.phase)
        assertEquals(listOf(OWNER, SOURCE, Intent.FLAG_GRANT_READ_URI_PERMISSION, PEER), f.actions.sends.single())
        val repeated = f.ui.sendShared(id)
        drain()
        assertTrue(repeated.isCompletedExceptionally)
        assertEquals(1, f.actions.sends.size)
        f.ui.receive(Intent(Intent.ACTION_SEND).putExtra(Intent.EXTRA_STREAM, SOURCE).addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION))
        assertEquals(id, f.inbox.snapshot(f.owner).slot?.id)
        f.actions.sendResult.complete("owned-offer")
        drain()
        assertTrue(original.isDone && !original.isCompletedExceptionally)
        assertNull(f.inbox.snapshot(f.owner).slot)
    }

    @Test fun finalAcknowledgementRetiresOnlyAfterTheExactOutgoingRowIsShown() = Fixture().use { f ->
        val id = f.import()
        f.select(id)
        val submitted = f.ui.sendShared(id)
        drain()
        f.actions.sendResult.complete("owned-offer")
        drain()
        assertFalse(submitted.isCompletedExceptionally)
        val ack = SubmittedSharedTransfer(OWNER, PEER, "owned-offer")
        assertEquals(ack, f.ui.submittedTransfer)
        assertTrue(f.ui.requestSubmittedTransfer(ack))
        val row = TransferView(ack.id, false, null, PEER, TransferPhase.Completed, 0, null, null,
            sessionCleanupPending = false, canResolve = false, historicalReceipt = false)
        for (entries in listOf(emptyList(), listOf(row.copy(id = "replacement")),
            listOf(row.copy(incoming = true)), listOf(row, row.copy(incoming = true)))) {
            f.actions.entries = entries
            f.ui.observeSubmittedTransferRow(ack)
            assertEquals(ack, f.ui.submittedTransfer)
        }
        f.actions.entries = listOf(row)
        f.actions.current = OWNER.copy(accountGeneration = OWNER.accountGeneration + 1)
        f.ui.observeSubmittedTransferRow(ack)
        assertEquals(ack, f.ui.submittedTransfer)
        assertFalse(f.ui.requestSubmittedTransfer(ack))
        f.actions.current = OWNER
        f.ui.report("An unrelated error")
        f.ui.observeSubmittedTransferRow(ack)
        assertNull(f.ui.submittedTransfer)
        assertNull(f.ui.requestedSubmittedTransfer)
        assertEquals("An unrelated error", f.ui.notice)
        assertEquals(1, f.actions.sends.size)
    }

    @Test fun freshIdleShareCanOpenReviewOnlyOnceWithoutChoosingOrSending() = Fixture().use { f ->
        val id = f.import()
        assertEquals(id, f.ui.freshReviewId)
        assertTrue(f.ui.takeFreshReview(id, OWNER, enabled = true))
        assertFalse(f.ui.takeFreshReview(id, OWNER, enabled = true))
        val draft = checkNotNull(f.inbox.snapshot(f.owner).slot)
        assertEquals(id, draft.id)
        assertNull(draft.recipient)
        assertEquals(0, f.actions.recipientCalls)
        assertTrue(f.actions.sends.isEmpty())
    }

    @Test fun rejectedSecondShareKeepsTheOriginalFreshReview() = Fixture().use { f ->
        val id = f.import()
        f.ui.receive(Intent(Intent.ACTION_SEND).putExtra(Intent.EXTRA_STREAM, SECOND_SOURCE)
            .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION))

        assertEquals(id, f.inbox.snapshot(f.owner).slot?.id)
        assertEquals(id, f.ui.freshReviewId)
        assertTrue(f.ui.takeFreshReview(id, OWNER, enabled = true))
        assertTrue(f.actions.sends.isEmpty())
    }

    @Test fun recreatedOpenReviewReadsTheRetainedFileOnceWithoutRearmingFreshShare() = Fixture().use { f ->
        val id = f.importMultiple()
        val draft = checkNotNull(f.inbox.snapshot(f.owner).slot)
        val source = checkNotNull(draft.source)
        assertEquals(SOURCE, source.uri)
        assertTrue(f.ui.takeFreshReview(id, OWNER, enabled = true))
        f.ui.notePreviewStarted(id, draft.fileIndex)
        assertFalse(f.ui.takeRestoredPreview(draft, OWNER, enabled = true))

        val saved = Bundle().also(f.ui::save)
        val oldActivity = f.controller.get()
        f.ui.destroy()
        f.controller.recreate()
        val newActivity = f.controller.get()
        assertNotSame(oldActivity, newActivity)
        val restoredOwner = checkNotNull(f.inbox.restoreOwner(
            checkNotNull(saved.getString("centeral.shared-file.activity-owner")), newActivity.taskId))
        val restored = SharedFileActivity(newActivity, restoredOwner, null, f.actions, f.inbox)
        try {
            assertNull(restored.freshReviewId)
            assertFalse(f.ui.previewIsCurrent(draft, OWNER, draft.fileIndex, source))
            assertEquals(draft, f.inbox.snapshot(restoredOwner).slot)
            assertTrue(restored.takeRestoredPreview(draft, OWNER, enabled = true))
            // A resolver failure leaves manual retry in charge of the same retained draft.
            assertFalse(restored.takeRestoredPreview(draft, OWNER, enabled = true))
            assertTrue(restored.previewIsCurrent(draft, OWNER, draft.fileIndex, source))
            assertNull(f.inbox.snapshot(restoredOwner).slot?.recipient)
            assertTrue(f.actions.sends.isEmpty())
        } finally { restored.destroy() }
    }

    @Test fun restoredPreviewWaitsForForegroundAndRejectsStaleBindingFileOrGrant() = Fixture().use { f ->
        f.importMultiple()
        val draft = checkNotNull(f.inbox.snapshot(f.owner).slot)
        val original = checkNotNull(draft.source)
        f.controller.pause()
        assertFalse(f.ui.takeRestoredPreview(draft, OWNER, enabled = true))
        f.controller.resume()
        assertFalse(f.ui.takeRestoredPreview(draft, OWNER, enabled = false))
        assertFalse(f.ui.takeRestoredPreview(draft.copy(fileIndex = 1), OWNER, enabled = true))
        assertFalse(f.ui.previewIsCurrent(draft, OWNER, 1, original))
        val replaced = OWNER.copy(providerGeneration = "other-provider")
        f.actions.current = replaced
        assertFalse(f.ui.takeRestoredPreview(draft, replaced, enabled = true))
        assertFalse(f.ui.previewIsCurrent(draft, OWNER, draft.fileIndex, original))
        f.actions.current = OWNER
        f.controller.get().readable = false
        assertFalse(f.ui.takeRestoredPreview(draft, OWNER, enabled = true))
        assertFalse(f.ui.previewIsCurrent(draft, OWNER, draft.fileIndex, original))
        f.controller.get().readable = true
        assertTrue(f.ui.takeRestoredPreview(draft, OWNER, enabled = true))
        assertTrue(f.inbox.cancel(f.owner, draft.id))
        f.import()
        assertFalse(f.ui.previewIsCurrent(draft, OWNER, draft.fileIndex, original))
        assertTrue(f.actions.sends.isEmpty())
    }

    @Test fun pausedReceiverDoesNotReopenPendingShare() = Fixture().use { f ->
        val id = f.import()
        assertEquals(id, f.ui.freshReviewId)
        f.controller.pause()
        assertNull(f.ui.freshReviewId)
        f.controller.resume()
        assertFalse(f.ui.takeFreshReview(id, OWNER, enabled = true))
        assertEquals(id, f.inbox.snapshot(f.owner).slot?.id)
        assertTrue(f.actions.sends.isEmpty())
    }

    @Test fun unavailableOrChangedOwnerKeepsPendingDraftWithoutDelayedOpening() = Fixture().use { f ->
        f.actions.current = null
        val pending = f.import()
        f.actions.current = OWNER
        assertFalse(f.ui.takeFreshReview(pending, OWNER, enabled = true))
        assertTrue(f.inbox.cancel(f.owner, pending))
        val fresh = f.import()
        f.actions.current = OWNER.copy(accountGeneration = OWNER.accountGeneration + 1)
        assertFalse(f.ui.takeFreshReview(fresh, f.actions.current, enabled = true))
        f.actions.current = OWNER
        assertFalse(f.ui.takeFreshReview(fresh, OWNER, enabled = true))
        assertEquals(fresh, f.inbox.snapshot(f.owner).slot?.id)
        assertTrue(f.actions.sends.isEmpty())
    }

    @Test fun multipleSharedFilesUseOneRecipientAndRequireSeparateCompletedTransfers() = Fixture().use { f ->
        val first = f.importMultiple()
        assertEquals(2, f.inbox.snapshot(f.owner).slot?.sources?.size)
        assertTrue(f.actions.sends.isEmpty())
        f.select(first)
        val firstSend = f.ui.sendShared(first)
        drain()
        assertFalse(firstSend.isDone)
        assertEquals(listOf(OWNER, SOURCE, Intent.FLAG_GRANT_READ_URI_PERMISSION, PEER), f.actions.sends.single())
        f.actions.entries = listOf(transfer("original", TransferPhase.AwaitingAcceptance))
        f.actions.sendResult.complete("original")
        drain()
        val next = checkNotNull(f.inbox.snapshot(f.owner).slot)
        assertNotEquals(first, next.id)
        assertFalse(f.ui.takeFreshReview(next.id, OWNER, enabled = true))
        assertEquals(1, next.fileIndex)
        assertEquals(SECOND_SOURCE, next.source?.uri)
        assertEquals(PEER, next.recipient)
        assertEquals(1, f.actions.sends.size)
        val unfinished = f.ui.sendShared(next.id)
        drain()
        assertTrue(unfinished.isCompletedExceptionally)
        assertEquals(1, f.actions.sends.size)
        f.actions.entries = listOf(transfer("original", TransferPhase.Completed))
        f.controller.get().unreadableUri = SECOND_SOURCE
        val expired = f.ui.sendShared(next.id)
        drain()
        assertTrue(expired.isCompletedExceptionally)
        assertEquals(1, f.actions.sends.size)
        f.controller.get().unreadableUri = null
        f.actions.sendResult = CompletableFuture()
        val secondSend = f.ui.sendShared(next.id)
        drain()
        assertEquals(listOf(OWNER, SECOND_SOURCE, Intent.FLAG_GRANT_READ_URI_PERMISSION, PEER), f.actions.sends.last())
        assertEquals(2, f.actions.sends.size)
        f.actions.sendResult.complete("second")
        drain()
        assertFalse(secondSend.isCompletedExceptionally)
        assertNull(f.inbox.snapshot(f.owner).slot)
    }

    @Test fun failedAndRetiredFirstTransfersCannotDispatchRemainingSharedFile() = Fixture().use { f ->
        val first = f.importMultiple()
        f.select(first)
        f.ui.sendShared(first)
        drain()
        f.actions.entries = listOf(transfer("original", TransferPhase.Cancelled))
        f.actions.sendResult.complete("original")
        drain()
        val next = checkNotNull(f.inbox.snapshot(f.owner).slot)
        val stopped = f.ui.sendShared(next.id)
        drain()
        assertTrue(stopped.isCompletedExceptionally)
        f.inbox.observeTransferOwner(OWNER.copy(accountGeneration = OWNER.accountGeneration + 1))
        f.inbox.observeTransferOwner(OWNER)
        f.actions.entries = listOf(transfer("original", TransferPhase.Completed))
        val stale = f.ui.sendShared(next.id)
        drain()
        assertTrue(stale.isCompletedExceptionally)
        assertEquals(1, f.actions.sends.size)
        assertTrue(f.inbox.cancel(f.owner, next.id))
        assertNull(f.inbox.snapshot(f.owner).slot)
    }

    private fun transfer(id: String, phase: TransferPhase) = TransferView(id, false, null, PEER, phase,
        0, null, null, false, false, false)

    @Test fun activeTransferAndRetirementRejectIncomingWithoutReplacingAClaim() = Fixture().use { f ->
        f.actions.ready = false
        f.ui.receive(Intent(Intent.ACTION_SEND).putExtra(Intent.EXTRA_STREAM, SOURCE).addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION))
        assertNull(f.inbox.snapshot(f.owner).slot)
        f.actions.ready = true
        val id = f.import()
        val before = f.inbox.snapshot(f.owner).slot
        f.actions.retiring = true
        f.ui.receive(Intent(Intent.ACTION_SEND).putExtra(Intent.EXTRA_STREAM, SOURCE).addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION))
        assertEquals(before, f.inbox.snapshot(f.owner).slot)
        assertEquals(id, f.inbox.snapshot(f.owner).slot?.id)
        assertTrue(f.actions.sends.isEmpty())
    }

    @Test fun loggedOutReviewNeedsFreshSelectionAndLateOwnerOrGrantLossCannotSend() = Fixture().use { f ->
        f.actions.current = null
        val id = f.import()
        assertNull(f.inbox.snapshot(f.owner).slot?.originalOwner)
        f.actions.current = OWNER
        assertTrue(f.ui.sendShared(id).isCompletedExceptionally)
        f.select(id)
        f.actions.lookup = CompletableFuture()
        val waiting = f.ui.sendShared(id)
        f.actions.current = OWNER.copy(accountGeneration = OWNER.accountGeneration + 1)
        f.actions.lookup.complete(listOf(PEER))
        drain()
        assertTrue(waiting.isCompletedExceptionally)
        assertTrue(f.actions.sends.isEmpty())
        f.actions.current = OWNER
        f.controller.get().readable = false
        f.actions.lookup = CompletableFuture.completedFuture(listOf(PEER))
        val expired = f.ui.sendShared(id)
        drain()
        assertTrue(expired.isCompletedExceptionally)
        assertTrue(f.actions.sends.isEmpty())
        assertEquals(SharedFilePhase.Pending, f.inbox.snapshot(f.owner).slot?.phase)
        f.controller.get().readable = true
        f.actions.lookup = CompletableFuture()
        val cancelledLookup = f.ui.sendShared(id)
        assertTrue(f.inbox.cancel(f.owner, id))
        val replacement = f.import()
        assertNotEquals(id, replacement)
        f.actions.lookup.complete(listOf(PEER))
        drain()
        assertTrue(cancelledLookup.isCompletedExceptionally)
        assertTrue(f.actions.sends.isEmpty())
        assertEquals(replacement, f.inbox.snapshot(f.owner).slot?.id)
        assertEquals(SharedFilePhase.Pending, f.inbox.snapshot(f.owner).slot?.phase)
        assertNull(f.ui.notice)
    }

    @Test fun synchronousSubmissionFailureKeepsConsumedClaimAndNeverRetries() {
        Fixture().use { f ->
        val id = f.import(); f.select(id); f.actions.throwSend = true
        val result = f.ui.sendShared(id); drain()
        assertTrue(result.isCompletedExceptionally)
        assertEquals(SharedFilePhase.Dispatching, f.inbox.snapshot(f.owner).slot?.phase)
        f.ui.sendShared(id); drain()
        assertEquals(1, f.actions.sends.size)
        assertFalse(f.inbox.cancel(f.owner, id))
        assertTrue(f.ui.notice.orEmpty().contains("could not be confirmed"))
        // Deliberately retained unknown local claim; no product cleanup success is inferred.
    }
        Fixture().use { f ->
            val id = f.import(); f.select(id); f.actions.rejectSend = true
            val rejected = f.ui.sendShared(id); drain()
            assertTrue(rejected.isCompletedExceptionally)
            assertEquals(1, f.actions.sends.size)
            assertNull(f.inbox.snapshot(f.owner).slot)
        }
    }

    @Test fun finalActivityDestructionStillAbandonsItsReturnedDestinationToken() = Fixture().use { f ->
        f.ui.chooseDestination(OWNER, "owned-incoming")
        val id = checkNotNull(f.inbox.snapshot(f.owner).slot).id
        f.controller.get().finish(); f.ui.finish(); f.ui.destroy()
        f.actions.destination.complete(TransferDestinationRequest("owned-token", "owned-incoming", "received.bin"))
        drain()
        assertEquals(listOf(OWNER to "owned-token"), f.actions.abandons)
        assertEquals(0, f.actions.destinationsAccepted)
        assertEquals(id, f.inbox.snapshot(f.owner).slot?.id)
        assertEquals(SharedFilePhase.Dispatching, f.inbox.snapshot(f.owner).slot?.phase)
        f.actions.abandonment.complete(Unit); drain()
        assertNull(f.inbox.snapshot(f.owner).slot)
        assertFalse(f.inbox.snapshot(f.owner).attached)
    }

    @Test fun destinationResultWithoutFilesCompositionWaitsForActualCleanup() = Fixture().use { f ->
        f.actions.destination.complete(TransferDestinationRequest("owned-token", "owned-incoming", "received.bin"))
        f.ui.chooseDestination(OWNER, "owned-incoming"); drain()
        val original = checkNotNull(f.inbox.snapshot(f.owner).slot).id
        val request = checkNotNull(shadowOf(f.controller.get()).nextStartedActivityForResult)
        assertTrue(f.controller.get().activityResultRegistry.dispatchResult(request.requestCode, Activity.RESULT_CANCELED, null))
        drain()
        assertEquals(listOf(OWNER to "owned-token"), f.actions.abandons)
        assertEquals(original, f.inbox.snapshot(f.owner).slot?.id)
        f.actions.abandonment.completeExceptionally(IllegalStateException("owned cleanup failure")); drain()
        assertEquals(SharedFilePhase.Dispatching, f.inbox.snapshot(f.owner).slot?.phase)
        assertEquals(0, f.actions.destinationsAccepted)
        assertTrue(f.ui.notice.orEmpty().contains("needs cleanup"))
        f.controller.get().finish(); f.ui.finish(); f.ui.destroy()
        val replacement = Robolectric.buildActivity(GrantActivity::class.java).create().start().resume()
        val nextOwner = f.inbox.createOwner(replacement.get().taskId)
        val next = SharedFileActivity(replacement.get(), nextOwner, null, f.actions, f.inbox)
        try {
            assertNull(f.inbox.snapshot(nextOwner).slot) // Never adopt the previous Activity's draft.
            assertTrue(f.inbox.snapshot(nextOwner).canRetryCleanup)
            f.actions.abandonment = CompletableFuture()
            assertTrue(next.retryDestinationCleanup())
            assertFalse(next.retryDestinationCleanup())
            assertEquals(listOf(OWNER to "owned-token", OWNER to "owned-token"), f.actions.abandons)
            assertTrue(f.inbox.snapshot(nextOwner).cleanupRunning)
            assertEquals(0, f.actions.destinationsAccepted)
            f.actions.abandonment.complete(Unit); drain()
            assertFalse(f.inbox.snapshot(nextOwner).busy)
            next.receive(Intent(Intent.ACTION_SEND).putExtra(Intent.EXTRA_STREAM, SOURCE).addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION))
            val fresh = checkNotNull(f.inbox.snapshot(nextOwner).slot).id
            assertFalse(f.inbox.complete(f.owner, original))
            assertEquals(fresh, f.inbox.snapshot(nextOwner).slot?.id)
        } finally {
            replacement.get().finish(); next.finish(); next.destroy(); replacement.pause().stop().destroy()
        }
    }

    @Test fun coldRestoreReportsOnlyAnOutstandingFileSelection() = Fixture().use { f ->
        val empty = Bundle().also(f.ui::save)
        f.ui.chooseSource(OWNER, PEER, null)
        val request = checkNotNull(shadowOf(f.controller.get()).nextStartedActivityForResult)
        val pending = Bundle().also(f.ui::save)
        assertTrue(f.controller.get().activityResultRegistry.dispatchResult(request.requestCode, Activity.RESULT_CANCELED, null))
        assertNull(f.inbox.snapshot(f.owner).slot)
        val cancelled = Bundle().also(f.ui::save)

        // Restore against an empty process inbox using the normal attachment path.
        fun checkRestore(saved: Bundle, expectedNotice: String?) {
            val replacement = Robolectric.buildActivity(GrantActivity::class.java, Intent(Intent.ACTION_MAIN))
                .create(saved).start().resume()
            val restored = SharedFileActivity.attach(replacement.get(), saved, f.actions, SharedFileInbox())
            try {
                assertEquals(expectedNotice, restored.notice)
                assertNull(restored.inbox.snapshot(restored.owner).slot)
                assertNull(shadowOf(replacement.get()).nextStartedActivityForResult)
            } finally {
                replacement.get().finish()
                restored.finish()
                restored.destroy()
                replacement.pause().stop().destroy()
            }
        }
        checkRestore(empty, null)
        checkRestore(cancelled, null)
        checkRestore(pending, "The previous shared file is no longer available. Share it again; nothing was resent.")
    }

    @Test fun restoredQueuedResultCanRunDuringOwnerConstructionWithoutASecondLaunch() {
        val first = Robolectric.buildActivity(GrantActivity::class.java).create().start().resume()
        val inbox = SharedFileInbox(); val owner = inbox.createOwner(first.get().taskId); val actions = Actions()
        val before = SharedFileActivity(first.get(), owner, null, actions, inbox)
        var firstDestroyed = false
        var second: org.robolectric.android.controller.ActivityController<GrantActivity>? = null
        var after: SharedFileActivity? = null
        try {
            actions.destination.complete(TransferDestinationRequest("original-token", "original-session", "received.bin"))
            before.chooseDestination(OWNER, "original-session"); drain()
            val request = checkNotNull(shadowOf(first.get()).nextStartedActivityForResult)
            val saved = Bundle(); first.saveInstanceState(saved); before.save(saved)
            before.destroy(); first.pause().stop().destroy(); firstDestroyed = true
            val replacement = Robolectric.buildActivity(GrantActivity::class.java).create(saved)
            second = replacement
            assertTrue(replacement.get().activityResultRegistry.dispatchResult(request.requestCode, Activity.RESULT_CANCELED, null))
            after = SharedFileActivity(replacement.get(), owner, null, actions, inbox)
            replacement.start().resume(); drain()
            assertNull(shadowOf(replacement.get()).nextStartedActivityForResult)
            assertEquals(listOf(OWNER to "original-token"), actions.abandons)
            actions.abandonment.complete(Unit); drain()
            assertNull(inbox.snapshot(owner).slot)
        } finally {
            actions.abandonment.complete(Unit); drain()
            second?.get()?.finish(); after?.finish(); after?.destroy()
            second?.pause()?.stop()?.destroy()
            if (!firstDestroyed) {
                first.get().finish(); before.finish(); before.destroy(); first.pause().stop().destroy()
            }
        }
    }

    @Test fun openDocumentsReviewsEveryFileForTheOriginalRecipientBeforeSending() = Fixture().use { f ->
        f.ui.chooseSource(OWNER, PEER, null)
        val request = checkNotNull(shadowOf(f.controller.get()).nextStartedActivityForResult)
        assertTrue(request.intent.getBooleanExtra(Intent.EXTRA_ALLOW_MULTIPLE, false))
        val flags = Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION
        val result = Intent().apply {
            clipData = android.content.ClipData.newRawUri("Files", SOURCE).apply { addItem(android.content.ClipData.Item(SECOND_SOURCE)) }
            addFlags(flags or Intent.FLAG_GRANT_WRITE_URI_PERMISSION)
        }
        assertTrue(f.controller.get().activityResultRegistry.dispatchResult(request.requestCode, Activity.RESULT_OK, result))
        drain()
        val draft = checkNotNull(f.inbox.snapshot(f.owner).slot)
        assertEquals(listOf(SOURCE, SECOND_SOURCE), draft.sources.map { it.uri })
        assertEquals(PEER, draft.recipient)
        val other = PEER.copy(deviceId = "e".repeat(64))
        assertThrows(IllegalStateException::class.java) { f.inbox.selectRecipient(f.owner, draft.id, OWNER, other, setOf(other)) }
        assertTrue(f.actions.sends.isEmpty())
        assertTrue(f.ui.takeFreshReview(draft.id, OWNER, true))
        f.ui.sendShared(draft.id); drain()
        assertEquals(listOf(OWNER, SOURCE, flags, PEER), f.actions.sends.single())
        f.actions.sendResult.complete("original"); drain()
        val next = checkNotNull(f.inbox.snapshot(f.owner).slot)
        assertEquals(draft.pickedOrigin, next.pickedOrigin)
        f.actions.entries = listOf(transfer("original", TransferPhase.Completed))
        f.controller.get().unreadableUri = SECOND_SOURCE
        val denied = f.ui.sendShared(next.id); drain()
        assertTrue(denied.isCompletedExceptionally)
        assertEquals(1, f.actions.sends.size)
        f.controller.get().unreadableUri = null
        f.actions.sendResult = CompletableFuture()
        f.ui.sendShared(next.id); drain()
        assertEquals(listOf(OWNER, SECOND_SOURCE, flags, PEER), f.actions.sends.last())
        f.actions.sendResult.complete("second"); drain()
        assertNull(f.inbox.snapshot(f.owner).slot)
    }

    @Test fun restoredSourceResultKeepsItsFreshReviewUntilResume() = withQueuedRestoredSource { f, replacement, restored, original ->
        val draft = checkNotNull(f.inbox.snapshot(f.owner).slot)
        assertEquals(original, draft.id)
        assertEquals(SharedFileKind.Share, draft.kind)
        assertEquals(OWNER, draft.originalOwner)
        assertEquals(PEER, draft.recipient)
        assertEquals(SOURCE, draft.source?.uri)
        assertNull(restored.freshReviewId)

        replacement.start().resume()
        assertEquals(draft.id, restored.freshReviewId)
        assertTrue(restored.takeFreshReview(draft.id, OWNER, enabled = true))
        assertFalse(restored.takeFreshReview(draft.id, OWNER, enabled = true))
        assertNull(shadowOf(replacement.get()).nextStartedActivityForResult)
        assertTrue(f.actions.sends.isEmpty())
    }

    @Test fun synchronousRestoredSourceResultCannotCrossAnAccountGeneration() = withQueuedRestoredSource(
        currentOwner = OWNER.copy(accountGeneration = OWNER.accountGeneration + 1),
    ) { f, replacement, restored, _ ->
        assertNull(f.inbox.snapshot(f.owner).slot)
        assertNotNull(restored.notice)
        replacement.start().resume()
        assertNull(restored.freshReviewId)
        assertNull(shadowOf(replacement.get()).nextStartedActivityForResult)
        assertTrue(f.actions.sends.isEmpty())
    }

    private fun withQueuedRestoredSource(
        currentOwner: TransferOwner = OWNER,
        verify: (Fixture, org.robolectric.android.controller.ActivityController<GrantActivity>, SharedFileActivity, String) -> Unit,
    ) = Fixture().use { f ->
        f.ui.chooseSource(OWNER, PEER, null)
        val original = checkNotNull(f.inbox.snapshot(f.owner).slot).id
        val request = checkNotNull(shadowOf(f.controller.get()).nextStartedActivityForResult)
        val saved = Bundle()
        f.controller.saveInstanceState(saved)
        f.ui.destroy()
        f.actions.current = currentOwner

        val replacement = Robolectric.buildActivity(GrantActivity::class.java).create(saved)
        var restored: SharedFileActivity? = null
        try {
            val result = Intent().setData(SOURCE).addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            assertTrue(replacement.get().activityResultRegistry.dispatchResult(request.requestCode, Activity.RESULT_OK, result))
            assertEquals(SharedFileKind.Source, f.inbox.snapshot(f.owner).slot?.kind)
            val attached = SharedFileActivity(replacement.get(), f.owner, null, f.actions, f.inbox)
            restored = attached
            // No looper drain or lifecycle event between registration and these assertions.
            verify(f, replacement, attached, original)
        } finally {
            replacement.get().finish()
            restored?.finish()
            restored?.destroy()
            replacement.pause().stop().destroy()
        }
    }

    @Test fun conflictingOrUnreadablePickerResultCannotCreateAReview() = Fixture().use { f ->
        val conflicting = Intent().setData(SECOND_SOURCE).addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION).apply {
            clipData = android.content.ClipData.newRawUri("Files", SOURCE)
        }
        for (result in listOf(conflicting, Intent().setData(SOURCE).addFlags(Intent.FLAG_GRANT_WRITE_URI_PERMISSION))) {
            f.ui.chooseSource(OWNER, PEER, null)
            val request = checkNotNull(shadowOf(f.controller.get()).nextStartedActivityForResult)
            assertTrue(f.controller.get().activityResultRegistry.dispatchResult(request.requestCode, Activity.RESULT_OK, result))
            drain()
            assertNull(f.inbox.snapshot(f.owner).slot)
            assertTrue(f.actions.sends.isEmpty())
        }
    }

    @Test fun replacingDeviceRouteDuringExplicitReviewLookupCannotSendPickedFile() = Fixture().use { f ->
        val peer = TransferRecipient(OWNER.accountId, PEER.deviceId)
        val route = DeviceSendSelection(OWNER, peer, "Laptop")
        val registration = f.ui.registerSourceRouteValidator { it == route }
        f.ui.chooseSource(OWNER, peer, route)
        val request = checkNotNull(shadowOf(f.controller.get()).nextStartedActivityForResult)
        assertTrue(f.controller.get().activityResultRegistry.dispatchResult(request.requestCode, Activity.RESULT_OK,
            Intent().setData(SOURCE).addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)))
        drain()
        val id = checkNotNull(f.inbox.snapshot(f.owner).slot).id
        assertTrue(f.actions.sends.isEmpty())
        f.actions.lookup = CompletableFuture()
        val send = f.ui.sendShared(id)
        registration.close()
        val replacement = f.ui.registerSourceRouteValidator { it == route }
        try {
            f.actions.lookup.complete(listOf(peer)); drain()
            assertTrue(send.isCompletedExceptionally)
            assertTrue(f.actions.sends.isEmpty())
            assertTrue(f.inbox.cancel(f.owner, id))
        } finally { replacement.close() }
    }

    @Test fun detachedOriginalDeviceRouteCannotDegradeIntoGenericRecipientSend() = Fixture().use { f ->
        val ownPeer = TransferRecipient(OWNER.accountId, PEER.deviceId)
        f.actions.lookup = CompletableFuture.completedFuture(listOf(ownPeer))
        val route = DeviceSendSelection(OWNER, ownPeer, "Owned laptop")
        val registration = f.ui.registerSourceRouteValidator { it == route }
        f.ui.chooseSource(OWNER, ownPeer, route)
        val request = checkNotNull(shadowOf(f.controller.get()).nextStartedActivityForResult)
        registration.close() // The original Files composition is now absent.
        assertTrue(f.controller.get().activityResultRegistry.dispatchResult(request.requestCode, Activity.RESULT_OK,
            Intent().setData(SOURCE).addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)))
        drain()
        assertTrue(f.actions.sends.isEmpty())
        assertNull(f.inbox.snapshot(f.owner).slot)
    }

    companion object {
        private val SOURCE = Uri.parse("content://owned.share.fixture/item")
        private val SECOND_SOURCE = Uri.parse("content://owned.share.fixture/second")
        private val OWNER = TransferOwner("a".repeat(64), 7, "b".repeat(64))
        private val PEER = TransferRecipient("c".repeat(64), "d".repeat(64))
    }
}
