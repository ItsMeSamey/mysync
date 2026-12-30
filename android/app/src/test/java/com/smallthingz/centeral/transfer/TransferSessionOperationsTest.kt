package com.smallthingz.centeral.transfer

import android.app.Application
import android.content.ContentProvider
import android.content.ContentValues
import android.content.Context
import android.content.ContextWrapper
import android.content.Intent
import android.content.pm.ProviderInfo
import android.database.Cursor
import android.database.MatrixCursor
import android.net.Uri
import android.os.ParcelFileDescriptor
import android.provider.OpenableColumns
import java.io.File
import java.nio.file.Files
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.ExecutionException
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicReference
import java.util.concurrent.atomic.AtomicLong
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import org.robolectric.annotation.LooperMode
import org.robolectric.shadows.ShadowContentResolver

/** Exercises the actual Kotlin journal and serial controller with disk reconstruction.
 * Only DocumentProvider and generation-bound transport are fixtures. No JNI/network. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, manifest = Config.NONE,
    shadows = [DirectoryChannelShadowLinux::class, DirectoryChannelShadowBlockGuardOs::class])
@LooperMode(LooperMode.Mode.PAUSED)
class TransferSessionOperationsTest {
    @Test fun actorCommitsImmutableIntentBeforeOpenAndRestartResolvesLostReplyWithoutSecondOpen() = fixture { f ->
        f.store.write(emptyList())
        val first = f.transport()
        first.loseOpenReply = true
        first.onOpen = { operation ->
            val persisted = TransferSessionOperations(TransferQueueStore(f.context), first).pending()!!
            assertEquals(operation.id, persisted.id)
            assertTrue(TransferSessionOperations.equalJson(operation.request(), persisted.request()))
            assertEquals(operation.transferId, f.store.read().single().getString("id"))
        }
        val actor = f.actor(first)
        await { actor.snapshot().canStartTransfer }
        val id = actor.send(f.sourceUri, Intent.FLAG_GRANT_READ_URI_PERMISSION, RECIPIENT).get(10, TimeUnit.SECONDS)
        try {
            await { actor.snapshot().entries.singleOrNull()?.phase == TransferPhase.OutcomeUnknown }
        } catch (failure: IllegalStateException) {
            val snapshot = actor.snapshot()
            System.err.println("OutcomeUnknown await failed: entries=${snapshot.entries.size}, " +
                "retiring=${snapshot.retiring}, canStart=${snapshot.canStartTransfer}, block=${snapshot.startBlock}, " +
                "error=${snapshot.error?.take(240)}, opened=${first.opened.size}, queried=${first.queried.size}, " +
                "closed=${first.closed.size}, retired=${first.retired.size}, legacy=${first.legacyCalls}")
            snapshot.entries.take(3).forEach { row ->
                System.err.println("Transfer state: phase=${row.phase}, cleanup=${row.sessionCleanupPending}, " +
                    "canResolve=${row.canResolve}, error=${row.error?.take(240)}")
            }
            throw failure
        }
        assertEquals(TransferPhase.OutcomeUnknown, actor.snapshot().entries.single().phase)
        assertFalse(actor.snapshot().canStartTransfer)
        assertEquals(TransferStartBlock.PreviousTransferRecovery, actor.snapshot().startBlock)
        assertEquals(1, first.opened.size)
        // Preserve unresolved debt through an ordinary actual-worker join, then reconstruct.
        first.queryFailure = "unavailable"
        assertTrue(actor.retire().get(10, TimeUnit.SECONDS).errors.isNotEmpty())
        assertWorkerStopped(first)
        val replacement = f.transport()
        val restarted = f.actor(replacement)
        await { restarted.snapshot().entries.singleOrNull()?.canResolve == true }
        assertEquals(id, restarted.snapshot().entries.single().id)
        restarted.reconcile(id).get(10, TimeUnit.SECONDS)
        await { restarted.snapshot().entries.singleOrNull()?.phase == TransferPhase.ReadyToResume }
        assertEquals(TransferPhase.ReadyToResume, restarted.snapshot().entries.single().phase)
        assertTrue(restarted.snapshot().canStartTransfer)
        assertNull(restarted.snapshot().startBlock)
        assertTrue(replacement.opened.isEmpty())
        assertEquals(listOf("session-1"), replacement.closed)
        assertEquals(first.opened.single().id, replacement.queried.first())
        restarted.resume(id).get(10, TimeUnit.SECONDS)
        await { restarted.snapshot().entries.singleOrNull()?.phase == TransferPhase.AwaitingAcceptance }
        assertFalse(restarted.snapshot().canStartTransfer)
        assertEquals(TransferStartBlock.ActiveTransfer, restarted.snapshot().startBlock)
        val next = replacement.opened.single().id
        assertEquals(first.opened.single().id.namespace, next.namespace)
        assertEquals(2L, next.sequence)
        assertEquals(0, first.legacyCalls + replacement.legacyCalls)
    }

    @Test fun explicitRejectionIsTerminalAcrossReplayRestartAndCannotResume() = sending(7) { f, actor, wire, id ->
        wire.rejectOutgoing("session-1")
        val rejected = wire.closedEvent("session-1", "rejected")
        await { wire.delivered >= rejected }
        actor.connectedRecipients().get(10, TimeUnit.SECONDS)
        assertEquals(TransferPhase.Declined, actor.snapshot().entries.single().phase)
        assertEquals("declined", f.store.read().single().getString("state"))
        assertFalse(actor.snapshot().entries.single().sessionCleanupPending)
        assertTrue(actor.snapshot().canStartTransfer)
        // Neither a late payload callback nor a generic closure may revive a rejected offer.
        deliver(actor, wire, "session-1", TransferFrame.Checkpoint(0))
        val closed = wire.closedEvent("session-1")
        await { wire.delivered >= closed }
        actor.connectedRecipients().get(10, TimeUnit.SECONDS)
        assertEquals(TransferPhase.Declined, actor.snapshot().entries.single().phase)
        assertTrue(wire.written.isEmpty())
        assertThrows(ExecutionException::class.java) { actor.resume(id).get(10, TimeUnit.SECONDS) }
        assertEquals(1, wire.opened.size)
        assertTrue(actor.retire().get(10, TimeUnit.SECONDS).errors.isEmpty())
        assertWorkerStopped(wire)
        val replacement = f.transport()
        val restored = f.actor(replacement)
        await { restored.snapshot().canStartTransfer }
        assertEquals(TransferPhase.Declined, restored.snapshot().entries.single().phase)
        assertThrows(ExecutionException::class.java) { restored.resume(id).get(10, TimeUnit.SECONDS) }
        assertTrue(replacement.opened.isEmpty())
    }

    @Test fun queriedRejectionSurvivesLostRetirementReplyAndRestartWithoutEvent() = fixture { f ->
        val wire = f.transport()
        val journal = f.journal(wire)
        val operation = f.begin(journal)
        journal.admit(operation)
        wire.rejectOutgoing("session-1")
        wire.loseRetireReply = true
        assertThrows(IllegalStateException::class.java) { journal.settle(operation) }
        val replacement = f.transport()
        val actor = f.actor(replacement)
        await { actor.snapshot().entries.singleOrNull()?.canResolve == true }
        actor.reconcile(ID).get(10, TimeUnit.SECONDS)
        assertEquals(TransferPhase.Declined, actor.snapshot().entries.single().phase)
        assertEquals("declined", f.store.read().single().getString("state"))
        assertTrue(journal.retirementAcknowledged(operation.id))
        assertTrue(replacement.opened.isEmpty())
        assertThrows(ExecutionException::class.java) { actor.resume(ID).get(10, TimeUnit.SECONDS) }
    }

    @Test fun automaticReceiverRestoresLostTerminalRetirementWithoutReplay() = fixture { f ->
        val wire = f.transport()
        val journal = f.journal(wire)
        val original = f.begin(journal)
        journal.admit(original)
        wire.rejectOutgoing("session-1")
        wire.loseRetireReply = true
        assertThrows(IllegalStateException::class.java) { journal.settle(original) }
        val replacement = f.transport()
        val actor = f.actor(replacement, automatic = true)
        await { actor.snapshot().canStartTransfer }
        assertEquals(TransferPhase.Declined, actor.snapshot().entries.single().phase)
        assertTrue(journal.retirementAcknowledged(original.id))
        assertEquals(listOf(original.id), replacement.queried)
        assertTrue(replacement.opened.isEmpty() && replacement.closed.isEmpty() && replacement.written.isEmpty())
        assertNull(actor.snapshot().recovery)
        val next = actor.send(f.sourceUri, Intent.FLAG_GRANT_READ_URI_PERMISSION, RECIPIENT).get(10, TimeUnit.SECONDS)
        assertNotEquals(ID, next)
        assertEquals(original.id.copy(sequence = original.id.sequence + 1), replacement.opened.single().id)
    }

    @Test fun automaticRecoveryNeverClosesOrReplaysAnUnconfirmedOriginal() = fixture { f ->
        val wire = f.transport()
        val journal = f.journal(wire)
        val original = f.begin(journal)
        journal.admit(original)
        val replacement = f.transport()
        val actor = f.actor(replacement, automatic = true)
        await { actor.snapshot().recovery != null }
        val ticket = checkNotNull(actor.snapshot().recovery)
        assertEquals(original.id, ticket.operationId)
        assertEquals(listOf(original.id), replacement.queried)
        assertFalse(actor.snapshot().canStartTransfer)
        assertThrows(ExecutionException::class.java) {
            actor.recoverOriginal(ticket.copy(owner = ticket.owner.copy(providerGeneration = "stale"))).get(10, TimeUnit.SECONDS)
        }
        assertThrows(ExecutionException::class.java) {
            actor.recoverOriginal(ticket.copy(operationId = original.id.copy(sequence = original.id.sequence + 1))).get(10, TimeUnit.SECONDS)
        }
        replacement.missing = true
        assertFalse(actor.recoverOriginal(ticket).get(10, TimeUnit.SECONDS))
        assertFalse(actor.snapshot().canStartTransfer)
        replacement.missing = false
        assertFalse(actor.recoverOriginal(ticket).get(10, TimeUnit.SECONDS))
        assertTrue(replacement.closed.isEmpty() && replacement.opened.isEmpty() && replacement.written.isEmpty() && replacement.retired.isEmpty())
        wire.rejectOutgoing("session-1")
        assertTrue(actor.recoverOriginal(ticket).get(10, TimeUnit.SECONDS))
        assertTrue(actor.snapshot().canStartTransfer)
        assertEquals(listOf(original.id), replacement.retired)
        assertNull(actor.snapshot().recovery)
        assertThrows(ExecutionException::class.java) { actor.recoverOriginal(ticket).get(10, TimeUnit.SECONDS) }
    }

    @Test fun automaticReceiverRecoversLostRetirementInSameActor() = fixture { f ->
        f.store.write(emptyList())
        val wire = f.transport()
        val actor = f.actor(wire, automatic = true)
        await { actor.snapshot().canStartTransfer }
        val id = actor.send(f.sourceUri, Intent.FLAG_GRANT_READ_URI_PERMISSION, RECIPIENT).get(10, TimeUnit.SECONDS)
        val original = wire.opened.single().id
        wire.rejectOutgoing("session-1")
        wire.loseRetireReply = true
        val event = wire.closedEvent("session-1", "rejected")
        await { wire.delivered >= event && actor.snapshot().canStartTransfer }
        assertEquals(id, actor.snapshot().entries.single().id)
        assertEquals(TransferPhase.Declined, actor.snapshot().entries.single().phase)
        assertEquals(listOf(original, original), wire.queried)
        assertEquals(listOf(original), wire.retired)
        assertEquals(1, wire.opened.size)
        assertTrue(wire.closed.isEmpty() && wire.written.isEmpty())
        assertNull(f.journal(wire).pending())
        assertNull(actor.snapshot().recovery)
    }

    @Test fun automaticRecoveryWrongDeviceRetainsOriginal() = fixture { f ->
        val wire = f.transport()
        val journal = f.journal(wire)
        val original = f.begin(journal)
        journal.admit(original)
        wire.rejectOutgoing("session-1")
        val replacement = f.transport(device = "55".repeat(32))
        val actor = f.actor(replacement, automatic = true)
        await { actor.snapshot().recovery != null }
        val ticket = checkNotNull(actor.snapshot().recovery)
        assertFalse(actor.snapshot().canStartTransfer)
        assertThrows(ExecutionException::class.java) { actor.recoverOriginal(ticket).get(10, TimeUnit.SECONDS) }
        assertTrue(replacement.queried.isEmpty() && replacement.retired.isEmpty() &&
            replacement.closed.isEmpty() && replacement.opened.isEmpty())
        assertEquals(original.id, checkNotNull(journal.pending()).id)
    }

    @Test fun ordinaryClosedOfferRemainsResumable() = sending(7) { f, actor, wire, id ->
        wire.close("session-1")
        val closed = wire.closedEvent("session-1")
        await { wire.delivered >= closed }
        actor.connectedRecipients().get(10, TimeUnit.SECONDS)
        assertEquals(TransferPhase.ReadyToResume, actor.snapshot().entries.single().phase)
        assertEquals("interrupted", f.store.read().single().getString("state"))
        val openEntered = CountDownLatch(1)
        val releaseOpen = CountDownLatch(1)
        wire.onOpen = {
            openEntered.countDown()
            check(releaseOpen.await(10, TimeUnit.SECONDS)) { "Test did not release resumed admission" }
        }
        val resume = actor.resume(id)
        try {
            assertTrue(openEntered.await(10, TimeUnit.SECONDS))
            // Register before admission finishes so the callback runs inside completion.
            val completed = resume.thenApply { actor.snapshot() }
            releaseOpen.countDown()
            assertEquals(TransferPhase.AwaitingAcceptance, completed.get(10, TimeUnit.SECONDS).entries.single().phase)
        } finally {
            releaseOpen.countDown()
            wire.onOpen = null
        }
        assertEquals(TransferPhase.AwaitingAcceptance, actor.snapshot().entries.single().phase)
        assertEquals(2, wire.opened.size)
    }

    @Test fun completedReceiptSurvivesReplayedRejection() = sending(7) { f, actor, wire, _ ->
        deliver(actor, wire, "session-1", TransferFrame.Checkpoint(0))
        deliver(actor, wire, "session-1", TransferFrame.Checkpoint(7))
        deliver(actor, wire, "session-1", TransferFrame.Complete)
        wire.rejectOutgoing("session-1")
        val rejected = wire.closedEvent("session-1", "rejected")
        await { wire.delivered >= rejected }
        actor.connectedRecipients().get(10, TimeUnit.SECONDS)
        assertEquals(TransferPhase.Completed, actor.snapshot().entries.single().phase)
        assertEquals("completed", f.store.read().single().getString("state"))
        assertEquals(7L, actor.snapshot().entries.single().transferredBytes)
    }

    @Test fun missingSameGenerationOperationIsFencedBeforeAnotherAllocation() = fixture { f ->
        val wire = f.transport()
        val journal = f.journal(wire)
        val first = f.begin(journal)
        journal.settle(first)
        assertEquals(listOf(first.id), wire.retired)
        assertNull(TransferSessionOperations(TransferQueueStore(f.context), wire).pending())
        assertTrue(journal.retirementAcknowledged(first.id))
        assertThrows(TransferProviderFailure::class.java) { wire.openOperation(first) }
        val second = f.begin(journal)
        assertEquals(first.id.namespace, second.id.namespace)
        assertEquals(first.id.sequence + 1, second.id.sequence)
        assertTrue(wire.opened.isEmpty())
    }

    @Test fun cancellationAfterDurableReservationPreventsOpenAndRetiresOnlyTheReservedHole() = fixture { f ->
        val wire = f.transport()
        val journal = f.journal(wire)
        val operation = f.begin(journal)
        assertThrows(IllegalStateException::class.java) { journal.admit(operation) { true } }
        assertEquals(operation.id, journal.pending()!!.id)
        assertTrue(wire.opened.isEmpty())
        journal.settle(operation)
        assertTrue(journal.retirementAcknowledged(operation.id))
        assertEquals(listOf(operation.id), wire.retired)
    }

    @Test fun delayedAdmissionRacingRetirementClosesExactSessionWithinBoundedLoop() = fixture { f ->
        val wire = f.transport()
        val journal = f.journal(wire)
        val operation = f.begin(journal)
        var raced = false
        wire.beforeRetire = {
            if (!raced) { raced = true; wire.admitSideEffect(operation) }
        }
        journal.settle(operation)
        assertEquals(listOf("session-1"), wire.closed)
        assertEquals(listOf(operation.id, operation.id), wire.retired)
        assertEquals(3, wire.queried.size)
        assertTrue(wire.opened.isEmpty())
        assertNull(journal.pending())
    }

    @Test fun newProviderMissingHistoryRetainsDebtAndNeverManufacturesRetirement() = fixture { f ->
        val original = f.transport()
        val operation = f.begin(f.journal(original))
        val replacement = f.transport("provider-new").apply { missing = true }
        val recovered = f.journal(replacement)
        assertThrows(IllegalStateException::class.java) { recovered.settle(recovered.pending()!!) }
        assertEquals(operation.id, recovered.pending()!!.id)
        assertTrue(replacement.retired.isEmpty())
        assertTrue(replacement.closed.isEmpty())
        assertTrue(replacement.opened.isEmpty())
        assertThrows(IllegalStateException::class.java) { f.begin(recovered) }
    }

    @Test fun exactDurableRecordPermitsNewProviderCleanupButChangedLocalDeviceDoesNot() = fixture { f ->
        val original = f.transport()
        val originalJournal = f.journal(original)
        val operation = f.begin(originalJournal)
        originalJournal.admit(operation)
        val wrongDevice = f.transport("provider-new", "99".repeat(32))
        assertThrows(IllegalStateException::class.java) { f.journal(wrongDevice).settle(operation) }
        assertTrue(wrongDevice.queried.isEmpty())
        val replacement = f.transport("provider-new")
        f.journal(replacement).settle(f.journal(replacement).pending()!!)
        assertEquals(listOf("session-1"), replacement.closed)
        assertEquals(listOf(operation.id), replacement.retired)
        assertTrue(replacement.opened.isEmpty())
    }

    @Test fun differentAccountOrApplicationCannotQueryOrRetireTheOriginalLedger() = fixture { f ->
        val operation = f.begin(f.journal(f.transport()))
        val wrongOwners = listOf(f.transport(account = "aa".repeat(32)), f.transport(app = "other.application"))
        wrongOwners.forEach { wire ->
            assertThrows(IllegalStateException::class.java) { f.journal(wire).settle(operation) }
            assertTrue(wire.queried.isEmpty())
            assertTrue(wire.retired.isEmpty())
            assertTrue(wire.opened.isEmpty())
        }
    }

    @Test fun lostRetireReplyIsResolvedOnlyByPreexistingDurableRetirementIntent() = fixture { f ->
        val wire = f.transport().apply { loseRetireReply = true }
        val journal = f.journal(wire)
        val operation = f.begin(journal)
        assertThrows(IllegalStateException::class.java) { journal.settle(operation) }
        assertTrue(journal.pending()!!.json().has("retire_provider"))
        val replacement = f.transport("provider-new")
        val reconstructed = f.journal(replacement)
        reconstructed.settle(reconstructed.pending()!!)
        assertTrue(reconstructed.retirementAcknowledged(operation.id))
        assertTrue(replacement.retired.isEmpty())
        assertTrue(replacement.opened.isEmpty())
    }

    @Test fun unsolicitedRetiredResponseDoesNotBecomeClosureEvidence() = fixture { f ->
        val wire = f.transport().apply { queryFailure = "operation_retired" }
        val journal = f.journal(wire)
        val operation = f.begin(journal)
        assertThrows(TransferProviderFailure::class.java) { journal.settle(operation) }
        assertEquals(operation.id, journal.pending()!!.id)
        assertFalse(journal.retirementAcknowledged(operation.id))
        assertTrue(wire.retired.isEmpty())
    }

    @Test fun unsupportedOperationNeverCallsLegacyOpenAndRetainsExactIntent() = fixture { f ->
        val wire = f.transport().apply { openFailure = "unknown_operation" }
        val journal = f.journal(wire)
        val operation = f.begin(journal)
        assertThrows(TransferProviderFailure::class.java) { journal.admit(operation) }
        assertEquals(operation.id, f.journal(wire).pending()!!.id)
        assertEquals(0, wire.legacyCalls)
        assertThrows(IllegalStateException::class.java) { f.begin(journal) }
    }

    @Test fun wrongRecordOrChangedObservedSessionCannotAuthorizeCloseOrRetirement() {
        val alterations: List<(JSONObject) -> Unit> = listOf(
            { it.put("owner_app", "another.app") },
            { it.put("protocol", "another.protocol") },
            { it.put("transport", "unreliable_datagram") },
            { it.getJSONObject("metadata").put("extra", "changed") },
            { it.getJSONObject("target").put("device_id", "99".repeat(32)) },
            { it.put("id", "different-session") },
            { it.put("created_at", 99L) },
        )
        alterations.forEach { change -> fixture { f ->
            val wire = f.transport()
            val journal = f.journal(wire)
            val operation = f.begin(journal)
            journal.admit(operation)
            wire.queryTransform = { value -> change(value); value }
            assertThrows(Exception::class.java) { journal.settle(journal.pending()!!) }
            assertTrue(wire.closed.isEmpty())
            assertTrue(wire.retired.isEmpty())
            assertEquals(operation.id, journal.pending()!!.id)
        } }
    }

    @Test fun corruptPendingAfterReturnedSessionAllowsOnlyExactCloseAndKeepsDiskEvidence() = fixture { f ->
        val wire = f.transport()
        val journal = f.journal(wire)
        val operation = f.begin(journal)
        val committed = f.target.readBytes()
        val corrupt = "{\"version\":2,\"outgoing\":[".toByteArray()
        wire.onOpen = { f.pending.writeBytes(corrupt) }
        assertThrows(Exception::class.java) { journal.admit(operation) }
        journal.closeReturnedAfterStorageFailure()
        assertEquals(listOf("session-1"), wire.closed)
        assertThrows(Exception::class.java) { f.begin(journal) }
        assertArrayEquals(committed, f.target.readBytes())
        assertArrayEquals(corrupt, f.pending.readBytes())
        assertTrue(wire.retired.isEmpty())
        assertEquals(1, wire.opened.size)
    }

    @Test fun failedIntentCommitDispatchesNothingAndPreservesCorruptPending() = fixture { f ->
        val wire = f.transport()
        val journal = f.journal(wire)
        val corrupt = "{\"version\":2}".toByteArray()
        f.pending.writeBytes(corrupt)
        assertThrows(Exception::class.java) { f.begin(journal) }
        assertTrue(wire.opened.isEmpty())
        assertTrue(wire.retired.isEmpty())
        assertArrayEquals(corrupt, f.pending.readBytes())
    }

    @Test fun completePendingIntentReconstructsNamespaceAndBlocksSecondAllocation() = fixture { f ->
        val wire = f.transport()
        val old = f.target.readBytes()
        val operation = f.begin(f.journal(wire))
        val prepared = f.target.readBytes()
        f.target.writeBytes(old)
        f.pending.writeBytes(prepared)
        val restarted = f.journal(wire)
        assertEquals(operation.id, restarted.pending()!!.id)
        assertFalse(f.pending.exists())
        assertThrows(IllegalStateException::class.java) { f.begin(restarted) }
        assertEquals(operation.id, restarted.pending()!!.id)
        assertTrue(wire.opened.isEmpty())
    }

    @Test fun legacyUnknownSurvivesMigrationAndActorCannotMintAReplacementIdentity() = fixture { f ->
        val legacy = f.store.read().single().put("state", "opening").put("provider_generation", "provider-old")
        f.target.writeText(JSONObject().put("version", 1).put("outgoing", JSONArray().put(legacy)).toString())
        val wire = f.transport()
        val actor = f.actor(wire)
        await { actor.snapshot().entries.singleOrNull()?.phase == TransferPhase.OutcomeUnknown }
        assertFalse(actor.snapshot().entries.single().canResolve)
        assertThrows(ExecutionException::class.java) { actor.cancel(ID).get(10, TimeUnit.SECONDS) }
        assertThrows(ExecutionException::class.java) {
            actor.send(f.sourceUri, Intent.FLAG_GRANT_READ_URI_PERMISSION, RECIPIENT).get(10, TimeUnit.SECONDS)
        }
        assertNull(f.journal(wire).pending())
        assertEquals("opening", f.store.read().single().getString("state"))
        assertTrue(wire.opened.isEmpty())
        assertTrue(wire.retired.isEmpty())
    }

    @Test fun exhaustedSequenceDoesNotWrapOrReplaceNamespace() = fixture { f ->
        val wire = f.transport()
        val journal = f.journal(wire)
        val operation = f.begin(journal)
        journal.settle(operation)
        val snapshot = f.store.readSnapshot()
        val ledger = snapshot.getJSONArray("operations").getJSONObject(0)
        ledger.put("retired_through", Long.MAX_VALUE - 1).put("next_sequence", Long.MAX_VALUE)
        f.store.writeSnapshot(snapshot)
        val before = f.target.readBytes()
        assertThrows(IllegalStateException::class.java) { f.begin(f.journal(wire)) }
        assertArrayEquals(before, f.target.readBytes())
        assertEquals(operation.id.namespace, ledger.getString("namespace"))
        assertTrue(wire.opened.isEmpty())
    }

    @Test fun ledgerRejectsRetirementAcrossHoleAndImmutableOfferChangesWithoutReplacingDisk() = fixture { f ->
        val wire = f.transport()
        f.begin(f.journal(wire))
        val before = f.target.readBytes()
        val skipped = f.store.readSnapshot()
        skipped.getJSONArray("operations").getJSONObject(0).getJSONObject("intent").put("sequence", 2)
        assertThrows(Exception::class.java) { f.store.writeSnapshot(skipped) }
        val changed = f.store.read().single()
        changed.put("peer_device", "99".repeat(32))
        assertThrows(Exception::class.java) { f.store.write(listOf(changed)) }
        assertArrayEquals(before, f.target.readBytes())
        assertFalse(f.pending.exists())
    }

    @Test fun actorRetirementWaitsForRealBlockedCleanupAndDocumentCancellationJoin() = fixture { f ->
        val wire = f.transport()
        val operation = f.begin(f.journal(wire))
        f.journal(wire).admit(operation)
        val queryEntered = CountDownLatch(1)
        val releaseQuery = CountDownLatch(1)
        val documentEntered = CountDownLatch(1)
        val releaseDocument = CountDownLatch(1)
        wire.beforeQuery = {
            queryEntered.countDown()
            check(releaseQuery.await(10, TimeUnit.SECONDS))
        }
        val actor = f.actor(wire) {
            documentEntered.countDown()
            check(releaseDocument.await(10, TimeUnit.SECONDS))
        }
        try {
            await { actor.snapshot().entries.singleOrNull()?.canResolve == true }
            val retirement = actor.retire()
            assertTrue(queryEntered.await(10, TimeUnit.SECONDS))
            assertTrue(documentEntered.await(10, TimeUnit.SECONDS))
            assertFalse(retirement.isDone)
            releaseQuery.countDown()
            await { wire.retired.isNotEmpty() }
            assertFalse(retirement.isDone)
            releaseDocument.countDown()
            assertTrue(retirement.get(10, TimeUnit.SECONDS).errors.isEmpty())
            assertWorkerStopped(wire)
        } finally { releaseQuery.countDown(); releaseDocument.countDown() }
    }

    @Test fun completedSenderHistoryStaysCompletedWhileOperationCleanupBlocksAnotherOpen() = fixture { f ->
        val wire = f.transport()
        val journal = f.journal(wire)
        val operation = f.begin(journal)
        journal.admit(operation)
        f.store.write(f.store.read().map { it.put("state", "completed") })
        val actor = f.actor(wire)
        await { actor.snapshot().entries.singleOrNull()?.phase == TransferPhase.Completed }
        assertTrue(actor.snapshot().entries.single().sessionCleanupPending)
        assertFalse(actor.snapshot().canStartTransfer)
        actor.retrySessionClose(ID).get(10, TimeUnit.SECONDS)
        await { actor.snapshot().canStartTransfer }
        assertEquals(TransferPhase.Completed, actor.snapshot().entries.single().phase)
        assertEquals("completed", f.store.read().single().getString("state"))
        assertEquals(1, wire.opened.size)
    }

    @Test fun legacyCompletedHistoryRetainsUnconfirmedCloseAcrossProviderGenerations() {
        for (provider in listOf("provider-old", "provider-new")) fixture { f ->
            val original = f.transport()
            val operation = f.begin(f.journal(original))
            original.admitSideEffect(operation)
            val legacy = f.store.read().single().put("state", "completed").put("session_id", "session-1")
                .put("provider_generation", "provider-old").put("session_closed", false)
            f.target.writeText(JSONObject().put("version", 1).put("outgoing", JSONArray().put(legacy)).toString())
            val wire = f.transport(provider)
            val actor = f.actor(wire)
            await { actor.snapshot().entries.singleOrNull()?.phase == TransferPhase.Completed }
            assertTrue(actor.snapshot().entries.single().sessionCleanupPending)
            assertFalse(actor.snapshot().canStartTransfer)
            assertThrows(ExecutionException::class.java) {
                actor.send(f.sourceUri, Intent.FLAG_GRANT_READ_URI_PERMISSION, RECIPIENT).get(10, TimeUnit.SECONDS)
            }
            if (provider == "provider-old") {
                actor.retrySessionClose(ID).get(10, TimeUnit.SECONDS)
                await { actor.snapshot().canStartTransfer }
                assertEquals(listOf("session-1"), wire.closed)
                assertTrue(f.store.read().single().getBoolean("session_closed"))
            } else {
                assertThrows(ExecutionException::class.java) { actor.retrySessionClose(ID).get(10, TimeUnit.SECONDS) }
                assertTrue(wire.closed.isEmpty())
                assertFalse(f.store.read().single().getBoolean("session_closed"))
            }
            assertEquals(TransferPhase.Completed, actor.snapshot().entries.single().phase)
            assertTrue(wire.opened.isEmpty())
        }
    }

    @Test fun senderTimingMeasuresRealWriteToFinalAckAndSeparatesCompleteWithoutPersistence() {
        val now = AtomicLong(1_000_000_000)
        sending(PREFERRED_TRANSFER_CHUNK + 7, clock = now::get) { fixture, actor, wire, _ ->
            deliver(actor, wire, "session-1", TransferFrame.Checkpoint(0))
            assertNull(actor.snapshot().entries.single().timing)
            now.set(2_000_000_000)
            deliver(actor, wire, "session-1", TransferFrame.Checkpoint(PREFERRED_TRANSFER_CHUNK.toLong()))
            now.set(3_000_000_000)
            deliver(actor, wire, "session-1", TransferFrame.Checkpoint(PREFERRED_TRANSFER_CHUNK.toLong() + 7))
            assertNull("Final payload ACK is not completed delivery", actor.snapshot().entries.single().timing)
            now.set(8_000_000_000)
            deliver(actor, wire, "session-1", TransferFrame.Complete)
            assertEquals(TransferTimingSummary(PREFERRED_TRANSFER_CHUNK.toLong() + 7, 2_000_000_000, 5_000_000_000),
                actor.snapshot().entries.single().timing)
            assertFalse(fixture.store.read().single().has("timing"))
            actor.retire().get(10, TimeUnit.SECONDS)
            assertNull(actor.snapshot().entries.single().timing)
            val replacement = fixture.actor(fixture.transport(provider = "replacement-provider"), clock = now::get)
            await { replacement.snapshot().entries.singleOrNull()?.phase == TransferPhase.Completed }
            assertNull("Restored receipt must not invent a live timing sample", replacement.snapshot().entries.single().timing)
        }
    }

    @Test fun senderTimingSuppressesAmbiguousFinishWriteAfterAcknowledgedPayload() {
        val now = AtomicLong(1_000_000_000)
        sending(7, clock = now::get) { _, actor, wire, _ ->
            deliver(actor, wire, "session-1", TransferFrame.Checkpoint(0))
            now.set(2_000_000_000)
            wire.onWrite = { _, frame -> if (frame == TransferFrame.Finish) error("Lost Finish reply") }
            deliver(actor, wire, "session-1", TransferFrame.Checkpoint(7))
            assertEquals(TransferPhase.Interrupted, actor.snapshot().entries.single().phase)
            assertNull(actor.snapshot().entries.single().timing)
            deliver(actor, wire, "session-1", TransferFrame.Complete)
            assertNull(actor.snapshot().entries.single().timing)
        }
    }

    @Test fun senderTimingIsWithdrawnWhenTerminalDecoderFindsAnIncompleteTrailingFrame() {
        val now = AtomicLong(1_000_000_000)
        val records = CopyOnWriteArrayList<String>()
        sending(7, clock = now::get, diagnosticFactory = { SenderAggregate(1, now::get, records::add) }) { _, actor, wire, _ ->
            deliver(actor, wire, "session-1", TransferFrame.Checkpoint(0))
            now.set(2_000_000_000)
            deliver(actor, wire, "session-1", TransferFrame.Checkpoint(7))
            now.set(3_000_000_000)
            val complete = wire.rawData("session-1", TransferFrame.Complete.encode() + byteArrayOf(0))
            await { wire.delivered >= complete }
            actor.connectedRecipients().get(10, TimeUnit.SECONDS)
            assertEquals(TransferPhase.Completed, actor.snapshot().entries.single().phase)
            assertEquals(TransferTimingSummary(7, 1_000_000_000, 1_000_000_000), actor.snapshot().entries.single().timing)
            repeat(2) {
                val closed = wire.closedEvent("session-1")
                await { wire.delivered >= closed }
                actor.connectedRecipients().get(10, TimeUnit.SECONDS)
                assertEquals("The existing completion receipt is preserved", TransferPhase.Completed,
                    actor.snapshot().entries.single().phase)
                assertEquals("Incomplete or closed transfer stream", actor.snapshot().entries.single().error)
                assertNull("Ambiguous trailing bytes invalidate only the new measurement", actor.snapshot().entries.single().timing)
                assertTrue("No irreversible success diagnostic may escape before decoder.finish", records.isEmpty())
            }
        }
    }

    @Test fun failedTerminalResultSurvivesReplayAndSettlementButResetsOnExplicitResume() = sending(7) { _, actor, wire, id ->
        deliver(actor, wire, "session-1", TransferFrame.Checkpoint(0))
        val partial = wire.rawData("session-1", byteArrayOf(0))
        await { wire.delivered >= partial }
        actor.connectedRecipients().get(10, TimeUnit.SECONDS)
        wire.close("session-1") // The provider's original session is closed before retirement.
        wire.loseRetireReply = true
        val firstClosed = wire.closedEvent("session-1")
        await { wire.delivered >= firstClosed }
        actor.connectedRecipients().get(10, TimeUnit.SECONDS)
        assertEquals("Incomplete or closed transfer stream", actor.snapshot().entries.single().error)
        assertTrue(wire.retired.isNotEmpty())
        wire.loseRetireReply = false
        val queryEntered = CountDownLatch(1)
        val releaseQuery = CountDownLatch(1)
        wire.beforeQuery = {
            queryEntered.countDown()
            check(releaseQuery.await(10, TimeUnit.SECONDS)) { "Test did not release settlement query" }
        }
        val retry = actor.retrySessionClose(id)
        try {
            assertTrue(queryEntered.await(10, TimeUnit.SECONDS))
            val completed = retry.thenApply { actor.snapshot() }
            releaseQuery.countDown()
            val settled = completed.get(10, TimeUnit.SECONDS).entries.single()
            assertEquals(TransferPhase.ReadyToResume, settled.phase)
            assertEquals("Incomplete or closed transfer stream", settled.error)
            assertFalse(settled.sessionCleanupPending)
        } finally {
            releaseQuery.countDown()
            wire.beforeQuery = null
        }
        assertEquals(TransferPhase.ReadyToResume, actor.snapshot().entries.single().phase)
        assertEquals("Successful explicit cleanup must retain the failed stream result",
            "Incomplete or closed transfer stream", actor.snapshot().entries.single().error)
        repeat(2) {
            val closed = wire.closedEvent("session-1")
            await { wire.delivered >= closed }
            actor.connectedRecipients().get(10, TimeUnit.SECONDS)
            assertEquals("Incomplete or closed transfer stream", actor.snapshot().entries.single().error)
            assertNull(actor.snapshot().entries.single().timing)
        }
        assertTrue(wire.retired.isNotEmpty())
        actor.resume(id).get(10, TimeUnit.SECONDS)
        val resumed = "session-${wire.opened.last().id.sequence}"
        assertNotEquals("session-1", resumed)
        val oldClosed = wire.closedEvent("session-1")
        await { wire.delivered >= oldClosed }
        actor.connectedRecipients().get(10, TimeUnit.SECONDS)
        assertEquals(TransferPhase.AwaitingAcceptance, actor.snapshot().entries.single().phase)
        deliver(actor, wire, resumed, TransferFrame.Checkpoint(0))
        deliver(actor, wire, resumed, TransferFrame.Checkpoint(7))
        deliver(actor, wire, resumed, TransferFrame.Complete)
        repeat(2) {
            val closed = wire.closedEvent(resumed)
            await { wire.delivered >= closed }
            actor.connectedRecipients().get(10, TimeUnit.SECONDS)
            assertEquals(TransferPhase.Completed, actor.snapshot().entries.single().phase)
            assertNull(actor.snapshot().entries.single().error)
            assertNull("Explicit resume has no fresh-attempt timing", actor.snapshot().entries.single().timing)
        }
    }

    @Test fun senderDiagnosticWaitsForCleanTerminalAndSettlementThenEmitsOnce() {
        val records = CopyOnWriteArrayList<String>()
        val ticks = AtomicLong(1)
        val payloadNow = AtomicLong(1)
        sending(7, clock = payloadNow::get, diagnosticFactory = { SenderAggregate(1, ticks::getAndIncrement, records::add) }) { f, actor, wire, _ ->
            deliver(actor, wire, "session-1", TransferFrame.Checkpoint(0))
            payloadNow.set(2)
            deliver(actor, wire, "session-1", TransferFrame.Checkpoint(7))
            payloadNow.set(3)
            deliver(actor, wire, "session-1", TransferFrame.Complete)
            assertEquals(TransferTimingSummary(7, 1, 1), actor.snapshot().entries.single().timing)
            assertTrue(records.isEmpty())
            assertEquals(listOf("session-1"), wire.closed.toList())
            assertTrue(wire.retired.isNotEmpty())
            assertTrue(f.store.read().single().getBoolean("session_closed"))
            repeat(2) {
                val closed = wire.closedEvent("session-1")
                await { wire.delivered >= closed }
                actor.connectedRecipients().get(10, TimeUnit.SECONDS)
            }
            assertEquals(1, records.size)
            assertTrue(records.single().contains("staged_read_count=1"))
            assertTrue(records.single().contains("frame_encode_count=1"))
            assertTrue(records.single().contains("local_write_call_count=1"))
            assertEquals(TransferPhase.Completed, actor.snapshot().entries.single().phase)
            assertNull(actor.snapshot().entries.single().error)
            assertFalse(f.store.read().single().toString().contains("send_aggregate"))
        }
    }

    @Test fun senderDiagnosticCannotEscapeFailedSettlementOrRetirement() {
        for (retire in listOf(false, true)) {
            val records = CopyOnWriteArrayList<String>()
            val ticks = AtomicLong(1)
            val payloadNow = AtomicLong(1)
            sending(7, clock = payloadNow::get, diagnosticFactory = { SenderAggregate(1, ticks::getAndIncrement, records::add) }) { f, actor, wire, _ ->
                deliver(actor, wire, "session-1", TransferFrame.Checkpoint(0))
                payloadNow.set(2)
                deliver(actor, wire, "session-1", TransferFrame.Checkpoint(7))
                payloadNow.set(3)
                if (!retire) wire.loseRetireReply = true
                deliver(actor, wire, "session-1", TransferFrame.Complete)
                assertTrue(records.isEmpty())
                if (retire) {
                    assertEquals(TransferTimingSummary(7, 1, 1), actor.snapshot().entries.single().timing)
                    assertTrue(actor.retire().get(10, TimeUnit.SECONDS).errors.isEmpty())
                    assertWorkerStopped(wire)
                    assertTrue(actor.snapshot().retiring)
                    assertNull(actor.snapshot().entries.single().timing)
                } else {
                    val operation = wire.opened.single().id
                    assertEquals(listOf(operation), wire.retired.toList())
                    val failed = actor.snapshot().entries.single()
                    assertEquals("Retire acknowledgement lost", failed.error)
                    assertEquals(TransferPhase.Completed, failed.phase)
                    assertTrue(failed.sessionCleanupPending)
                    assertFalse(actor.snapshot().canStartTransfer)
                    assertNull(failed.timing)
                    assertEquals(operation, f.journal(wire).pending()?.id)
                    wire.loseRetireReply = false
                    val closed = wire.closedEvent("session-1")
                    await { wire.delivered >= closed }
                    actor.connectedRecipients().get(10, TimeUnit.SECONDS)
                    assertNull(f.journal(wire).pending())
                    assertTrue(f.journal(wire).retirementAcknowledged(operation))
                    assertEquals(listOf(operation), wire.opened.map { it.id })
                    assertEquals(listOf(operation), wire.retired.toList())
                    assertFalse(actor.snapshot().entries.single().sessionCleanupPending)
                    assertTrue(actor.snapshot().canStartTransfer)
                    assertNull(actor.snapshot().entries.single().timing)
                }
                assertEquals(TransferPhase.Completed, actor.snapshot().entries.single().phase)
                assertEquals("completed", f.store.read().single().getString("state"))
                assertTrue(records.isEmpty())
            }
        }
    }

    @Test fun senderDiagnosticWaitsForTheEntireTerminalEventBatchToSucceed() {
        val records = CopyOnWriteArrayList<String>()
        val ticks = AtomicLong(1)
        val payloadNow = AtomicLong(1)
        sending(7, clock = payloadNow::get, diagnosticFactory = { SenderAggregate(1, ticks::getAndIncrement, records::add) }) { _, actor, wire, _ ->
            deliver(actor, wire, "session-1", TransferFrame.Checkpoint(0))
            payloadNow.set(2)
            deliver(actor, wire, "session-1", TransferFrame.Checkpoint(7))
            payloadNow.set(3)
            deliver(actor, wire, "session-1", TransferFrame.Complete)
            assertEquals(TransferTimingSummary(7, 1, 1), actor.snapshot().entries.single().timing)
            wire.appendInvalidSequence = true
            val closed = wire.closedEvent("session-1")
            await { wire.delivered >= closed }
            actor.connectedRecipients().get(10, TimeUnit.SECONDS)
            assertNotNull(actor.snapshot().error)
            assertNull(actor.snapshot().entries.single().timing)
            assertTrue(records.isEmpty())
        }
    }

    @Test fun senderDiagnosticUnsupportedTransportAndSinkFailureDoNotChangeDelivery() {
        for (unsupported in listOf(false, true)) {
            val calls = java.util.concurrent.atomic.AtomicInteger()
            val ticks = AtomicLong(1)
            val payloadNow = AtomicLong(1)
            sending(7, clock = payloadNow::get, diagnosticFactory = { SenderAggregate(1, ticks::getAndIncrement) {
                calls.incrementAndGet(); error("Optional sink failure")
            } }) { _, actor, wire, _ ->
                wire.observeChunks = !unsupported
                deliver(actor, wire, "session-1", TransferFrame.Checkpoint(0))
                payloadNow.set(2)
                deliver(actor, wire, "session-1", TransferFrame.Checkpoint(7))
                payloadNow.set(3)
                deliver(actor, wire, "session-1", TransferFrame.Complete)
                assertEquals(TransferTimingSummary(7, 1, 1), actor.snapshot().entries.single().timing)
                repeat(2) {
                    val closed = wire.closedEvent("session-1")
                    await { wire.delivered >= closed }
                    actor.connectedRecipients().get(10, TimeUnit.SECONDS)
                }
                assertEquals(if (unsupported) 0 else 1, calls.get())
                assertEquals(1, chunks(wire).size)
                assertEquals(TransferPhase.Completed, actor.snapshot().entries.single().phase)
                assertNull(actor.snapshot().entries.single().error)
                assertNotNull(actor.snapshot().entries.single().timing)
            }
        }
    }

    @Test fun outgoingWindowBoundsUnacknowledgedBytesAndRefillsOnlyAfterOrderedAck() = sending(20 * PREFERRED_TRANSFER_CHUNK) { _, actor, wire, _ ->
        deliver(actor, wire, "session-1", TransferFrame.Checkpoint(0))
        assertEquals(16, chunks(wire).size)
        chunks(wire).forEachIndexed { index, chunk ->
            assertEquals(index.toLong() * PREFERRED_TRANSFER_CHUNK, chunk.offset)
            assertEquals(PREFERRED_TRANSFER_CHUNK, chunk.bytes.size)
        }
        assertEquals(0L, actor.snapshot().entries.single().transferredBytes)
        deliver(actor, wire, "session-1", TransferFrame.Checkpoint(PREFERRED_TRANSFER_CHUNK.toLong()))
        assertEquals(17, chunks(wire).size)
        assertEquals(16L * PREFERRED_TRANSFER_CHUNK, chunks(wire).last().offset)
        assertEquals(PREFERRED_TRANSFER_CHUNK.toLong(), actor.snapshot().entries.single().transferredBytes)
        assertFalse(wire.written.any { it.second == TransferFrame.Finish })
    }

    @Test fun outgoingWindowRejectsDuplicateSkippedBackwardAndUnalignedAcknowledgments() {
        for (bad in listOf(0L, PREFERRED_TRANSFER_CHUNK.toLong(), 3L * PREFERRED_TRANSFER_CHUNK, PREFERRED_TRANSFER_CHUNK.toLong() + 1)) {
            sending(20 * PREFERRED_TRANSFER_CHUNK) { _, actor, wire, _ ->
                deliver(actor, wire, "session-1", TransferFrame.Checkpoint(0))
                deliver(actor, wire, "session-1", TransferFrame.Checkpoint(PREFERRED_TRANSFER_CHUNK.toLong()))
                deliver(actor, wire, "session-1", TransferFrame.Checkpoint(bad))
                assertEquals(TransferPhase.Interrupted, actor.snapshot().entries.single().phase)
                assertNull(actor.snapshot().entries.single().timing)
                assertEquals(PREFERRED_TRANSFER_CHUNK.toLong(), actor.snapshot().entries.single().transferredBytes)
                assertEquals(17, chunks(wire).size)
                assertEquals(listOf("session-1"), wire.closed.toList())
            }
        }
    }

    @Test fun outgoingWindowRequiresDurableTailAckAndCompleteBeforeSuccess() = sending(PREFERRED_TRANSFER_CHUNK + 7) { _, actor, wire, _ ->
        deliver(actor, wire, "session-1", TransferFrame.Checkpoint(0))
        assertEquals(listOf(PREFERRED_TRANSFER_CHUNK, 7), chunks(wire).map { it.bytes.size })
        deliver(actor, wire, "session-1", TransferFrame.Checkpoint(PREFERRED_TRANSFER_CHUNK.toLong()))
        assertFalse(wire.written.any { it.second == TransferFrame.Finish })
        deliver(actor, wire, "session-1", TransferFrame.Checkpoint(PREFERRED_TRANSFER_CHUNK.toLong() + 7))
        assertEquals(1, wire.written.count { it.second == TransferFrame.Finish })
        assertEquals(TransferPhase.Sending, actor.snapshot().entries.single().phase)
        deliver(actor, wire, "session-1", TransferFrame.Complete)
        assertEquals(TransferPhase.Completed, actor.snapshot().entries.single().phase)
        assertEquals(listOf("session-1"), wire.closed.toList())
    }

    @Test fun preferredBoundaryAndSingleByteTailPreservePayloadAndCompletionOrdering() {
        for (size in listOf(PREFERRED_TRANSFER_CHUNK, PREFERRED_TRANSFER_CHUNK + 1)) {
            sending(size) { fixture, actor, wire, _ ->
                deliver(actor, wire, "session-1", TransferFrame.Checkpoint(0))
                val sent = chunks(wire)
                assertEquals(if (size == PREFERRED_TRANSFER_CHUNK) listOf(PREFERRED_TRANSFER_CHUNK)
                    else listOf(PREFERRED_TRANSFER_CHUNK, 1), sent.map { it.bytes.size })
                val payload = sent.fold(ByteArray(0)) { bytes, chunk ->
                    assertEquals(bytes.size.toLong(), chunk.offset)
                    bytes + chunk.bytes
                }
                assertArrayEquals(File(fixture.root, "source.txt").readBytes(), payload)
                assertEquals(checkNotNull(actor.snapshot().entries.single().offer).sha256, transferSha256(payload))
                sent.forEach { chunk ->
                    assertFalse(wire.written.any { it.second == TransferFrame.Finish })
                    deliver(actor, wire, "session-1", TransferFrame.Checkpoint(chunk.offset + chunk.bytes.size))
                }
                assertEquals(1, wire.written.count { it.second == TransferFrame.Finish })
                assertNotEquals(TransferPhase.Completed, actor.snapshot().entries.single().phase)
                deliver(actor, wire, "session-1", TransferFrame.Complete)
                assertEquals(TransferPhase.Completed, actor.snapshot().entries.single().phase)
            }
        }
    }

    @Test fun outgoingWindowEmptyAndFullyResumedFilesNeedNoChunks() {
        for (size in listOf(0, PREFERRED_TRANSFER_CHUNK + 7)) sending(size) { _, actor, wire, _ ->
            deliver(actor, wire, "session-1", TransferFrame.Checkpoint(size.toLong()))
            assertTrue(chunks(wire).isEmpty())
            assertEquals(1, wire.written.count { it.second == TransferFrame.Finish })
            assertNotEquals(TransferPhase.Completed, actor.snapshot().entries.single().phase)
            deliver(actor, wire, "session-1", TransferFrame.Complete)
            assertEquals(TransferPhase.Completed, actor.snapshot().entries.single().phase)
            assertNull(actor.snapshot().entries.single().timing)
        }
    }

    @Test fun outgoingWindowNeverAcceptsPrematureCompleteOrCheckpointPastEof() {
        for (frame in listOf(TransferFrame.Complete, TransferFrame.Checkpoint(PREFERRED_TRANSFER_CHUNK.toLong() + 1))) {
            sending(PREFERRED_TRANSFER_CHUNK) { _, actor, wire, _ ->
                deliver(actor, wire, "session-1", frame)
                assertEquals(TransferPhase.Interrupted, actor.snapshot().entries.single().phase)
                assertEquals(0L, actor.snapshot().entries.single().transferredBytes)
                assertTrue(chunks(wire).isEmpty())
            }
        }
    }

    @Test fun outgoingWindowCancellationInterruptsFirstBatchAndRetirementJoinsWorker() {
        for (retire in listOf(false, true)) sending(20 * PREFERRED_TRANSFER_CHUNK) { _, actor, wire, id ->
            val entered = CountDownLatch(1)
            val release = CountDownLatch(1)
            wire.onWrite = { _, frame ->
                if (frame is TransferFrame.Chunk) {
                    entered.countDown()
                    check(release.await(10, TimeUnit.SECONDS))
                }
            }
            wire.data("session-1", TransferFrame.Checkpoint(0))
            try {
                assertTrue(entered.await(10, TimeUnit.SECONDS))
                assertEquals(TransferPhase.Sending, actor.snapshot().entries.single().phase)
                val stopped = if (retire) actor.retire() else actor.cancel(id)
                release.countDown()
                stopped.get(10, TimeUnit.SECONDS)
                assertEquals(1, chunks(wire).size)
                assertEquals(0L, actor.snapshot().entries.single().transferredBytes)
                assertNull(actor.snapshot().entries.single().timing)
                assertEquals(listOf("session-1"), wire.closed.toList())
                if (retire) assertWorkerStopped(wire)
                else assertEquals(TransferPhase.Cancelled, actor.snapshot().entries.single().phase)
            } finally { release.countDown() }
        }
    }

    @Test fun retirementWaitsForActualThreadExitAfterExecutorTermination() = fixture { f ->
        f.store.write(emptyList())
        val executorRunnableReturned = CountDownLatch(1)
        val releaseThreadExit = CountDownLatch(1)
        val terminationObserved = CountDownLatch(1)
        val ownedThread = AtomicReference<Thread>()
        val joiningThread = AtomicReference<Thread>()
        val executor = java.util.concurrent.ScheduledThreadPoolExecutor(1, java.util.concurrent.ThreadFactory { command ->
            Thread({
                try { command.run() }
                finally {
                    executorRunnableReturned.countDown()
                    var interrupted = false
                    while (true) {
                        try { releaseThreadExit.await(); break }
                        catch (_: InterruptedException) { interrupted = true }
                    }
                    if (interrupted) Thread.currentThread().interrupt()
                }
            }, "Transfer-retirement-exit-fixture").also { ownedThread.set(it) }
        }).apply { setExecuteExistingDelayedTasksAfterShutdownPolicy(false) }
        val scheduler = object : java.util.concurrent.ScheduledExecutorService by executor {
            override fun awaitTermination(timeout: Long, unit: TimeUnit): Boolean =
                executor.awaitTermination(timeout, unit).also { terminated ->
                    if (terminated) {
                        joiningThread.set(Thread.currentThread())
                        terminationObserved.countDown()
                    }
                }
        }
        val wire = f.transport()
        val actor = FileTransferController(f.context, ACCOUNT, 7, workerFactory = { scheduler }) { _, _, _ -> wire }
        try {
            actor.connectedRecipients().get(10, TimeUnit.SECONDS)
            val retirement = actor.retire()
            assertSame(retirement, actor.retire())
            val aliveAtCompletion = retirement.thenApply { checkNotNull(ownedThread.get()).isAlive }
            assertTrue(executorRunnableReturned.await(10, TimeUnit.SECONDS))
            assertTrue(terminationObserved.await(10, TimeUnit.SECONDS))
            val workerThread = checkNotNull(ownedThread.get())
            assertSame(wire.worker.get(), workerThread)
            assertTrue(executor.isTerminated)
            assertTrue(workerThread.isAlive)
            val joiner = checkNotNull(joiningThread.get())
            fun joiningWorker(): Boolean = joiner.stackTrace.any {
                it.className == "java.lang.Thread" && it.methodName == "join"
            }
            // Observe actual progress after awaitTermination, so merely delaying the join task
            // cannot make the old implementation pass this pending-future assertion.
            val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
            while (!retirement.isDone && !joiningWorker()) {
                check(System.nanoTime() < deadline) { "Retirement did not join the held worker" }
                Thread.yield()
            }
            assertFalse("Executor termination must not complete retirement while its worker is alive", retirement.isDone)
            assertTrue(joiningWorker())
            releaseThreadExit.countDown()
            assertTrue(retirement.get(10, TimeUnit.SECONDS).errors.isEmpty())
            assertFalse(aliveAtCompletion.get(10, TimeUnit.SECONDS))
            assertWorkerStopped(wire)
        } finally {
            releaseThreadExit.countDown()
            actor.retire().get(10, TimeUnit.SECONDS)
            assertWorkerStopped(wire)
        }
    }

    @Test fun cancellationCompletionPublishesAdmissionAndUnresolvedCleanupWithoutAnotherPoll() {
        for ((loseRetirementReply, retire) in listOf(false to false, true to false, false to true)) fixture { f ->
            f.store.write(emptyList())
            val pausePolls = java.util.concurrent.atomic.AtomicBoolean()
            val polls = java.util.concurrent.atomic.AtomicInteger()
            val executor = java.util.concurrent.ScheduledThreadPoolExecutor(1).apply {
                setExecuteExistingDelayedTasksAfterShutdownPolicy(false)
            }
            val scheduler = object : java.util.concurrent.ScheduledExecutorService by executor {
                override fun schedule(command: Runnable, delay: Long, unit: TimeUnit): java.util.concurrent.ScheduledFuture<*> =
                    executor.schedule(Runnable {
                        if (!pausePolls.get()) { polls.incrementAndGet(); command.run() }
                    }, delay, unit)
            }
            val chunkEntered = CountDownLatch(1)
            val releaseChunk = CountDownLatch(1)
            val documentEntered = CountDownLatch(1)
            val releaseDocument = CountDownLatch(1)
            val wire = f.transport().apply { allowPayload = true }
            val actor = FileTransferController(f.context, ACCOUNT, 7, cancelDocumentIo = { storage ->
                documentEntered.countDown()
                check(releaseDocument.await(10, TimeUnit.SECONDS)) { "Test did not release document cancellation" }
                storage.cancelPendingIo()
            }, workerFactory = { scheduler }) { _, _, _ -> wire }
            try {
                await { actor.snapshot().canStartTransfer }
                val id = actor.send(f.sourceUri, Intent.FLAG_GRANT_READ_URI_PERMISSION, RECIPIENT).get(10, TimeUnit.SECONDS)
                wire.onWrite = { _, frame ->
                    if (frame is TransferFrame.Chunk) {
                        chunkEntered.countDown()
                        check(releaseChunk.await(10, TimeUnit.SECONDS)) { "Test did not release payload write" }
                    }
                }
                wire.data("session-1", TransferFrame.Checkpoint(0))
                assertTrue(chunkEntered.await(10, TimeUnit.SECONDS))
                pausePolls.set(true)
                wire.loseRetireReply = loseRetirementReply
                val cancellation = actor.cancel(id)
                val completed = cancellation.handle { _, failure -> actor.snapshot() to failure }
                releaseChunk.countDown()
                assertTrue(documentEntered.await(10, TimeUnit.SECONDS))
                await { actor.snapshot().entries.single().phase == TransferPhase.Cancelled &&
                    actor.snapshot().startBlock == TransferStartBlock.DocumentClosing }
                assertFalse(cancellation.isDone)
                val pollsBeforeCompletion = polls.get()
                val retirement = if (retire) actor.retire() else null
                releaseDocument.countDown()
                val (snapshot, failure) = completed.get(10, TimeUnit.SECONDS)
                assertEquals(pollsBeforeCompletion, polls.get())
                assertEquals(TransferPhase.Cancelled, snapshot.entries.single().phase)
                assertEquals(retire, snapshot.retiring)
                assertEquals(!loseRetirementReply && !retire, snapshot.canStartTransfer)
                assertEquals(if (loseRetirementReply) TransferStartBlock.PreviousTransferRecovery else null, snapshot.startBlock)
                assertEquals(loseRetirementReply, snapshot.entries.single().sessionCleanupPending)
                assertEquals(loseRetirementReply, f.journal(wire).pending() != null)
                if (loseRetirementReply) assertNotNull(failure) else assertNull(failure)
                retirement?.let { assertTrue(it.get(10, TimeUnit.SECONDS).errors.isEmpty()) }
            } finally {
                releaseChunk.countDown()
                releaseDocument.countDown()
                actor.retire().get(10, TimeUnit.SECONDS)
                assertWorkerStopped(wire)
            }
        }
    }

    @Test fun outgoingWindowAmbiguousWriteIsNotReplayedAndDoesNotAdvanceProgress() = sending(20 * PREFERRED_TRANSFER_CHUNK) { _, actor, wire, _ ->
        wire.onWrite = { _, frame -> if (frame is TransferFrame.Chunk) error("Lost write reply") }
        deliver(actor, wire, "session-1", TransferFrame.Checkpoint(0))
        assertEquals(TransferPhase.Interrupted, actor.snapshot().entries.single().phase)
        assertEquals(1, chunks(wire).size)
        assertEquals(0L, actor.snapshot().entries.single().transferredBytes)
        deliver(actor, wire, "session-1", TransferFrame.Checkpoint(PREFERRED_TRANSFER_CHUNK.toLong()))
        assertEquals(1, chunks(wire).size)
        assertEquals(0L, actor.snapshot().entries.single().transferredBytes)
        assertNull(actor.snapshot().entries.single().timing)
    }

    @Test fun outgoingWindowExplicitResumeStartsAtDurableCheckpointAndIgnoresOldSession() = sending(20 * PREFERRED_TRANSFER_CHUNK) { _, actor, wire, id ->
        deliver(actor, wire, "session-1", TransferFrame.Checkpoint(0))
        deliver(actor, wire, "session-1", TransferFrame.Checkpoint(PREFERRED_TRANSFER_CHUNK.toLong()))
        // A malformed ACK closes this session; normal reconciliation retires its operation.
        deliver(actor, wire, "session-1", TransferFrame.Checkpoint(0))
        actor.reconcile(id).get(10, TimeUnit.SECONDS)
        actor.resume(id).get(10, TimeUnit.SECONDS)
        val newSession = "session-${wire.opened.last().id.sequence}"
        assertNotEquals("session-1", newSession)
        deliver(actor, wire, "session-1", TransferFrame.Checkpoint(2L * PREFERRED_TRANSFER_CHUNK))
        assertTrue(wire.written.none { it.first == newSession })
        // Resume an arbitrary durable offset accepted from a legacy maximum-sized sender.
        val resumedAt = MAX_TRANSFER_CHUNK.toLong() + 7
        deliver(actor, wire, newSession, TransferFrame.Checkpoint(resumedAt))
        val fresh = wire.written.filter { it.first == newSession }.map { it.second }.filterIsInstance<TransferFrame.Chunk>()
        assertEquals(16, fresh.size)
        assertEquals(resumedAt, fresh.first().offset)
        assertEquals(resumedAt, actor.snapshot().entries.single().transferredBytes)
        deliver(actor, wire, newSession, TransferFrame.Checkpoint(resumedAt + PREFERRED_TRANSFER_CHUNK))
        assertEquals(resumedAt + PREFERRED_TRANSFER_CHUNK, actor.snapshot().entries.single().transferredBytes)
    }

    private fun sending(size: Int, clock: () -> Long = android.os.SystemClock::elapsedRealtimeNanos,
        diagnosticFactory: () -> SenderAggregate? = { null },
        action: (Fixture, FileTransferController, FakeTransport, String) -> Unit) = fixture { f ->
        f.store.write(emptyList())
        File(f.root, "source.txt").writeBytes(ByteArray(size) { (it % 251).toByte() })
        val wire = f.transport().apply { allowPayload = true }
        val actor = f.actor(wire, clock = clock, diagnosticFactory = diagnosticFactory)
        await { actor.snapshot().canStartTransfer }
        val id = actor.send(f.sourceUri, Intent.FLAG_GRANT_READ_URI_PERMISSION, RECIPIENT).get(10, TimeUnit.SECONDS)
        await { actor.snapshot().entries.singleOrNull()?.phase == TransferPhase.AwaitingAcceptance }
        action(f, actor, wire, id)
    }
    private fun chunks(wire: FakeTransport): List<TransferFrame.Chunk> = wire.written.map { it.second }.filterIsInstance<TransferFrame.Chunk>()
    private fun deliver(actor: FileTransferController, wire: FakeTransport, session: String, frame: TransferFrame) {
        val sequence = wire.data(session, frame)
        await { wire.delivered >= sequence }
        // events() returned on the real actor; this queued call joins handling/publication.
        actor.connectedRecipients().get(10, TimeUnit.SECONDS)
    }

    private class SharedProviderHistory {
        val sessions = ConcurrentHashMap<TransferOperationId, JSONObject>()
        val floors = ConcurrentHashMap<String, Long>()
    }
    private class FakeTransport(
        private val history: SharedProviderHistory,
        provider: String = "provider-old",
        private val device: String = LOCAL_DEVICE,
        account: String = ACCOUNT,
        app: String = APP,
    ) : TransferTransport {
        override val owner = TransferOwner(account, 7, provider)
        override val appId = app
        val opened = CopyOnWriteArrayList<TransferOperationIntent>()
        val queried = CopyOnWriteArrayList<TransferOperationId>()
        val retired = CopyOnWriteArrayList<TransferOperationId>()
        val closed = CopyOnWriteArrayList<String>()
        val worker = AtomicReference<Thread?>()
        var allowPayload = false
        var observeChunks = true
        val written = CopyOnWriteArrayList<Pair<String, TransferFrame>>()
        val records = CopyOnWriteArrayList<JSONObject>()
        @Volatile var delivered = 0L
        @Volatile var appendInvalidSequence = false
        var onWrite: ((String, TransferFrame) -> Unit)? = null
        fun data(session: String, frame: TransferFrame): Long = rawData(session, frame.encode())
        @Synchronized fun rawData(session: String, bytes: ByteArray): Long {
            val sequence = records.size.toLong() + 1
            val payload = JSONArray().also { array -> bytes.forEach { array.put(it.toInt() and 255) } }
            records += JSONObject().put("sequence", sequence).put("event", JSONObject()
                .put("type", "session_data").put("session_id", session).put("payload", payload))
            return sequence
        }
        @Synchronized fun closedEvent(session: String, status: String = "closed"): Long {
            val sequence = records.size.toLong() + 1
            records += JSONObject().put("sequence", sequence).put("event", JSONObject()
                .put("type", "session_changed").put("id", session).put("status", status))
            return sequence
        }
        @Volatile var legacyCalls = 0
        @Volatile var loseOpenReply = false
        @Volatile var loseRetireReply = false
        @Volatile var missing = false
        @Volatile var openFailure: String? = null
        @Volatile var queryFailure: String? = null
        var onOpen: ((TransferOperationIntent) -> Unit)? = null
        var beforeRetire: (() -> Unit)? = null
        var beforeQuery: (() -> Unit)? = null
        var queryTransform: ((JSONObject) -> JSONObject)? = null
        override fun register() { worker.compareAndSet(null, Thread.currentThread()) }
        override fun localDeviceId(): String = device
        override fun connectedRecipients(): List<TransferRecipient> = listOf(RECIPIENT)
        override fun open(recipient: TransferRecipient, offer: TransferOffer): String {
            legacyCalls++
            error("Legacy Open must never be invoked")
        }
        fun admitSideEffect(operation: TransferOperationIntent): JSONObject {
            if (operation.id.sequence <= (history.floors[operation.id.namespace] ?: 0)) throw TransferProviderFailure("operation_retired")
            return history.sessions.computeIfAbsent(operation.id) {
                operation.request().put("id", "session-${operation.id.sequence}").put("owner_app", APP)
                    .put("status", "requested").put("created_at", operation.id.sequence)
            }
        }
        override fun openOperation(intent: TransferOperationIntent): JSONObject {
            openFailure?.let { throw TransferProviderFailure(it) }
            val result = admitSideEffect(intent)
            opened += intent
            onOpen?.invoke(intent)
            if (loseOpenReply) error("Reply lost after admission")
            return JSONObject(result.toString())
        }
        override fun sessionOperation(operation: TransferOperationId): JSONObject? {
            queried += operation
            beforeQuery?.invoke()
            queryFailure?.let { throw TransferProviderFailure(it) }
            if (operation.sequence <= (history.floors[operation.namespace] ?: 0)) throw TransferProviderFailure("operation_retired")
            if (missing) return null
            return history.sessions[operation]?.let { raw ->
                JSONObject(raw.toString()).let { queryTransform?.invoke(it) ?: it }
            }
        }
        override fun retireOperations(namespace: String, through: Long) {
            retired += TransferOperationId(namespace, through)
            beforeRetire?.invoke()
            if (history.sessions.any { (id, session) -> id.namespace == namespace && id.sequence <= through &&
                    session.getString("status") !in setOf("closed", "rejected") }) throw TransferProviderFailure("operation_active")
            history.floors[namespace] = maxOf(history.floors[namespace] ?: 0, through)
            if (loseRetireReply) error("Retire acknowledgement lost")
        }
        fun rejectOutgoing(sessionId: String) {
            history.sessions.values.single { it.getString("id") == sessionId }.put("status", "rejected")
        }
        override fun close(sessionId: String) {
            closed += sessionId
            history.sessions.values.single { it.getString("id") == sessionId }.put("status", "closed")
        }
        override fun peer(sessionId: String): TransferPeer = TransferPeer(sessionId, PEER, DEVICE, true)
        override fun accept(sessionId: String): Unit = error("Unexpected incoming acceptance")
        override fun reject(sessionId: String): Unit = error("Unexpected incoming rejection")
        override fun write(sessionId: String, frame: TransferFrame) {
            check(allowPayload) { "No fixture authorizes payload" }
            written += sessionId to frame
            onWrite?.invoke(sessionId, frame)
        }
        override fun writeObservedChunk(sessionId: String, frame: TransferFrame.Chunk, aggregate: SenderAggregate) {
            if (!observeChunks) return super<TransferTransport>.writeObservedChunk(sessionId, frame, aggregate)
            FileTransferProvider.writeObservedChunkFrame(sessionId, frame, aggregate) { session, bytes ->
                write(session, TransferFrame.decode(bytes))
                JSONObject().put("result", "applied")
            }
        }
        override fun events(after: Long): List<TransferEventRecord> {
            worker.compareAndSet(null, Thread.currentThread())
            return records.filter { it.getLong("sequence") > after }.also { batch ->
                batch.lastOrNull()?.let { delivered = it.getLong("sequence") }
            }.let { batch ->
                if (appendInvalidSequence && batch.isNotEmpty()) batch + JSONObject().put("sequence", 0)
                else batch
            }.map { TransferEventRecord(it) }
        }
    }
    private class Fixture : AutoCloseable {
        val root = Files.createTempDirectory("centeral-session-operation-test-").toFile()
        val context = object : ContextWrapper(RuntimeEnvironment.getApplication()) {
            override fun getApplicationContext(): Context = this
            override fun getNoBackupFilesDir(): File = File(root, "private").also { it.mkdirs() }
        }
        val store = TransferQueueStore(context)
        val target = File(context.noBackupFilesDir, "file-transfer-selections-v1/queue.json")
        val pending = File(context.noBackupFilesDir, "file-transfer-selections-v1/queue.next")
        val sourceUri: Uri = Uri.parse("content://transfer.operation.fixture/source")
        private val history = SharedProviderHistory()
        private val actors = mutableListOf<FileTransferController>()
        init {
            val source = File(root, "source.txt").apply { writeText("owned bytes") }
            val documents = SourceDocument(source)
            documents.attachInfo(context, ProviderInfo().apply { authority = "transfer.operation.fixture" })
            ShadowContentResolver.registerProviderInternal("transfer.operation.fixture", documents)
            store.write(listOf(JSONObject().put("id", ID).put("local_account", ACCOUNT)
                .put("peer_account", PEER).put("peer_device", DEVICE).put("source_uri", sourceUri.toString())
                .put("flags", Intent.FLAG_GRANT_READ_URI_PERMISSION).put("state", "prepared").put("offer", OFFER.toJson())))
        }
        fun transport(provider: String = "provider-old", device: String = LOCAL_DEVICE,
            account: String = ACCOUNT, app: String = APP) = FakeTransport(history, provider, device, account, app)
        fun journal(wire: FakeTransport) = TransferSessionOperations(TransferQueueStore(context), wire)
        fun begin(journal: TransferSessionOperations) = journal.begin(ID, RECIPIENT, OFFER)
        fun actor(wire: FakeTransport, clock: () -> Long = android.os.SystemClock::elapsedRealtimeNanos,
            diagnosticFactory: () -> SenderAggregate? = { null },
            automatic: Boolean = false, cancel: (SafTransferStorage) -> Unit = { it.cancelPendingIo() }): FileTransferController =
            FileTransferController(context, ACCOUNT, 7, cancel, monotonicNanos = clock, diagnosticFactory = diagnosticFactory, automaticReceives = automatic) { _, _, _ -> wire }.also { actors += it }
        override fun close() {
            actors.forEach { it.retire().get(10, TimeUnit.SECONDS) }
            check(root.deleteRecursively())
        }
    }
    private class SourceDocument(private val source: File) : ContentProvider() {
        override fun onCreate() = true
        override fun getType(uri: Uri) = "text/plain"
        override fun query(uri: Uri, projection: Array<out String>?, selection: String?, selectionArgs: Array<out String>?, sortOrder: String?): Cursor =
            MatrixCursor(arrayOf(OpenableColumns.DISPLAY_NAME)).apply { addRow(arrayOf("source.txt")) }
        override fun openFile(uri: Uri, mode: String): ParcelFileDescriptor {
            check(mode == "r")
            return ParcelFileDescriptor.open(source, ParcelFileDescriptor.MODE_READ_ONLY)
        }
        override fun insert(uri: Uri, values: ContentValues?): Uri? = error("Read-only fixture")
        override fun update(uri: Uri, values: ContentValues?, selection: String?, selectionArgs: Array<out String>?) = error("Read-only fixture")
        override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?) = error("Read-only fixture")
    }
    private fun fixture(action: (Fixture) -> Unit) { Fixture().use(action) }
    private fun await(predicate: () -> Boolean) {
        val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
        while (!predicate()) {
            check(System.nanoTime() < deadline) { "Actor did not reach the expected state" }
            Thread.sleep(5)
        }
    }
    private fun assertWorkerStopped(wire: FakeTransport) {
        assertFalse("Retirement joins the actual actor thread", checkNotNull(wire.worker.get()).isAlive)
    }
    companion object {
        private val ACCOUNT = "11".repeat(32)
        private val PEER = "22".repeat(32)
        private val DEVICE = "33".repeat(32)
        private val LOCAL_DEVICE = "44".repeat(32)
        private val ID = "55".repeat(16)
        private const val APP = "com.smallthingz.centeral.files.qa"
        private val RECIPIENT = TransferRecipient(PEER, DEVICE)
        private val OFFER = TransferOffer(ID, "source.txt", 11, transferSha256("owned bytes".toByteArray()))
    }
}
