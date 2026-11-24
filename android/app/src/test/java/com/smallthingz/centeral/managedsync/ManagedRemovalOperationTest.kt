package com.smallthingz.centeral.managedsync

import android.app.Application
import android.content.Context
import android.content.ContextWrapper
import com.smallthingz.centeral.AccountOperationOwner
import com.smallthingz.centeral.AccountOperation
import com.smallthingz.centeral.Identity
import com.smallthingz.centeral.PreparedDashboardOutcome
import com.smallthingz.centeral.network.VpnJournalStorage
import com.smallthingz.centeral.transfer.DirectoryChannelShadowLinux
import com.smallthingz.centeral.transfer.DirectoryChannelShadowBlockGuardOs
import java.io.File
import java.io.IOException
import java.nio.file.Files
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicReference
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.job
import kotlinx.coroutines.withTimeout

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, shadows = [DirectoryChannelShadowLinux::class, DirectoryChannelShadowBlockGuardOs::class])
class ManagedRemovalOperationTest {
    @Test fun sameAppRecordReregistrationAfterReviewCannotBeAdoptedOrStopped() = fixture { f ->
        actor(f) { actor ->
            val reviewed = actor.review()
            f.server.binding = binding("replacement-registration")
            assertTrue(sameRemovalJson(reviewed.binding().getJSONObject("app"), f.server.binding.getJSONObject("app")))
            assertTrue(actor.removal.submit(actor.owner, IDENTITY, actor.epoch, actor.token, reviewed))
            actor.await { actor.owner.snapshot().dashboard.operation == null }
            assertTrue(actor.owner.snapshot().dashboard.error.orEmpty().contains("changed after review"))
            assertEquals(0, actor.stops.get())
            assertEquals(0, actor.releases.get())
            assertEquals(0, f.server.removals)
            assertNull(f.journal().read())
            assertEquals(actor.epoch, actor.owner.snapshot().accountGeneration)
        }
    }

    @Test fun reviewedBindingCannotBeMutatedThroughCaptureInputOrReturnedJson() = fixture { f ->
        actor(f) { actor ->
            val reviewed = actor.review()
            f.server.binding.put("registration_revision", "replacement-registration")
            reviewed.binding().put("registration_revision", "caller-replacement")
            reviewed.binding().getJSONObject("app").put("display_name", "Other")
            assertEquals("opaque/original:revision", reviewed.binding().getString("registration_revision"))
            assertEquals(" Sample ", reviewed.displayName)
            assertEquals(" Sample ", reviewed.binding().getJSONObject("app").getString("display_name"))
            assertEquals(0, actor.stops.get())
            assertNull(f.journal().read())
        }
    }

    @Test fun providerReplacementAfterReviewRejectsBeforeManagedStop() = fixture { f ->
        actor(f) { actor ->
            val reviewed = actor.review()
            actor.provider = "f".repeat(64)
            assertTrue(actor.removal.submit(actor.owner, IDENTITY, actor.epoch, actor.token, reviewed))
            actor.await { actor.owner.snapshot().dashboard.operation == null }
            assertTrue(actor.owner.snapshot().dashboard.error.orEmpty().contains("Provider changed"))
            assertEquals(0, actor.stops.get())
            assertEquals(0, f.server.removals)
            assertNull(f.journal().read())
        }
    }

    @Test fun sameAccountAtNewEpochCannotSubmitAnOlderReview() = fixture { f ->
        actor(f) { actor ->
            val reviewed = actor.review()
            assertTrue(actor.owner.submit(AccountOperation.Restore) { IDENTITY })
            actor.await { actor.owner.snapshot().operation == null }
            val currentEpoch = actor.owner.snapshot().accountGeneration
            assertTrue(currentEpoch > reviewed.accountGeneration)
            actor.owner.attachDashboardUi(actor.token, IDENTITY, currentEpoch)
            assertFalse(actor.removal.submit(actor.owner, IDENTITY, currentEpoch, actor.token, reviewed))
            assertEquals(0, actor.stops.get())
            assertEquals(0, f.server.removals)
        }
    }

    @Test fun restoredIntentRecoversWithoutStoppingTheNewlyReviewedRegistration() = fixture { f ->
        f.client().prepare(f.server.binding)
        f.server.binding = binding("replacement-registration")
        actor(f) { actor ->
            val reviewed = actor.review()
            assertTrue(actor.removal.submit(actor.owner, IDENTITY, actor.epoch, actor.token, reviewed))
            actor.await { actor.owner.snapshot().dashboard.operation == null }
            assertEquals(0, actor.stops.get())
            assertEquals(0, actor.releases.get())
            assertEquals(0, f.server.removals)
            assertEquals(1, f.server.cancellations)
            assertTrue(f.server.registrationPresent)
            assertEquals("replacement-registration", f.server.binding.getString("registration_revision"))
        }
    }

    @Test fun lostReplyReconstructionQueriesOriginalReceiptWithoutRepeatingRemoval() = fixture { f ->
        val first = f.client()
        first.prepare(f.server.binding)
        val before = checkNotNull(f.journal().read())
        f.server.loseUnregister = true
        assertTrue(first.execute() is PreparedDashboardOutcome.Uncertain)
        assertFalse(f.server.registrationPresent)
        val recovered = f.client()
        assertFalse(recovered.prepare(f.server.binding))
        val recoveredOutcome = recovered.execute() as PreparedDashboardOutcome.Completed
        assertTrue(recoveredOutcome.error.orEmpty().contains("previous app removal"))
        assertEquals(1, f.server.removals)
        assertEquals(0, f.server.cancellations)
        val saved = checkNotNull(f.journal().read())
        assertEquals(before.getString("namespace"), saved.getString("namespace"))
        assertTrue(sameRemovalJson(before.getJSONObject("active").getJSONObject("expected"),
            saved.getJSONObject("active").getJSONObject("expected")))
        recovered.acknowledgeAndRetire()
        assertTrue(checkNotNull(f.journal().read()).isNull("active"))
        assertEquals(1L, f.server.retiredThrough)
    }

    @Test fun absentQueryRequiresCancellationFenceAndNeverRepeatsOriginalDispatch() = fixture { f ->
        f.client().prepare(f.server.binding)
        val restored = f.client()
        restored.prepare(f.server.binding)
        val outcome = restored.execute() as PreparedDashboardOutcome.Completed
        assertTrue(outcome.error.orEmpty().contains("cancelled"))
        assertEquals(0, f.server.removals)
        assertEquals(1, f.server.cancellations)
        assertEquals(listOf("get_app_registration_binding", "get_app_unregister_operation", "cancel_app_unregister_operation"), f.server.names)
    }

    @Test fun ordinaryErrorAndMalformedReceiptAreNotTerminalProof() = fixture { f ->
        val client = f.client(); client.prepare(f.server.binding)
        f.server.untypedError = true
        assertTrue(client.execute() is PreparedDashboardOutcome.Uncertain)
        f.server.untypedError = false
        f.server.wrongReceipt = true
        assertTrue(client.reconcile() is PreparedDashboardOutcome.Uncertain)
        assertTrue(checkNotNull(f.journal().read()).getJSONObject("active").isNull("receipt"))
        assertEquals(0L, f.server.retiredThrough)
        f.server.wrongReceipt = false
        assertTrue(client.reconcile() is PreparedDashboardOutcome.Completed)
        assertEquals(1, f.server.removals)
    }

    @Test fun successfulReceiptWithAmbiguousLocalCommitRecoversPersistedExactIntent() = fixture { f ->
        val actual = f.journal()
        var fail = true
        val uncertain = object : RemovalJournal {
            override fun read() = actual.read()
            override fun write(value: JSONObject) {
                actual.write(value)
                if (fail && value.optJSONObject("active")?.optJSONObject("receipt") != null) {
                    fail = false; throw IOException("Receipt commit returned ambiguously")
                }
            }
        }
        val client = f.client(uncertain); client.prepare(f.server.binding)
        assertTrue(client.execute() is PreparedDashboardOutcome.Uncertain)
        val recovered = f.client(); recovered.prepare(f.server.binding)
        assertTrue(recovered.execute() is PreparedDashboardOutcome.Completed)
        assertEquals(1, f.server.removals)
    }

    @Test fun intentCommitFailureCannotDispatchAndReconstructionCancelsSavedIntent() = fixture { f ->
        val actual = f.journal()
        val failing = object : RemovalJournal {
            override fun read() = actual.read()
            override fun write(value: JSONObject) { actual.write(value); throw IOException("Intent commit reply lost") }
        }
        assertTrue(runCatching { f.client(failing).prepare(f.server.binding) }.isFailure)
        assertEquals(0, f.server.removals)
        val recovered = f.client(); recovered.prepare(f.server.binding)
        assertTrue(recovered.execute() is PreparedDashboardOutcome.Completed)
        assertEquals(0, f.server.removals)
        assertEquals(1, f.server.cancellations)
    }

    @Test fun historicalReceiptDoesNotRelabelOriginalRegistrationOrProvider() = fixture { f ->
        val client = f.client(); client.prepare(f.server.binding)
        f.server.loseUnregister = true
        assertTrue(client.execute() is PreparedDashboardOutcome.Uncertain)
        f.server.binding = binding("new-registration", "e".repeat(32))
        val recovered = f.client(provider = "f".repeat(64)); recovered.prepare(f.server.binding)
        assertTrue(recovered.execute() is PreparedDashboardOutcome.Completed)
        val expected = checkNotNull(f.journal().read()).getJSONObject("active").getJSONObject("expected")
        assertEquals("opaque/original:revision", expected.getString("registration_revision"))
        assertEquals(INSTANCE, expected.getString("provider_instance"))
        assertEquals(1, f.server.removals)
    }

    @Test fun replacementCancellationCannotCloseAnUnknownOriginalDispatch() = fixture { f ->
        val client = f.client(); client.prepare(f.server.binding)
        f.server.untypedError = true
        assertTrue(client.execute() is PreparedDashboardOutcome.Uncertain)
        f.server.untypedError = false
        f.server.decisionInstance = "e".repeat(32)
        assertTrue(client.reconcile() is PreparedDashboardOutcome.Uncertain)
        assertEquals(1, f.server.cancellations)
        assertEquals(0L, f.server.retiredThrough)
        val reconstructed = f.client(); reconstructed.prepare(f.server.binding)
        assertTrue(reconstructed.execute() is PreparedDashboardOutcome.Uncertain)
        assertEquals(1, f.server.removals)
    }

    @Test fun neverDispatchedIntentMayUseReplacementCancellationFence() = fixture { f ->
        f.client().prepare(f.server.binding)
        f.server.decisionInstance = "e".repeat(32)
        val reconstructed = f.client(); reconstructed.prepare(f.server.binding)
        assertTrue(reconstructed.execute() is PreparedDashboardOutcome.Completed)
        assertEquals(0, f.server.removals)
        assertEquals(1, f.server.cancellations)
    }

    @Test fun trustedJoinedBasisIsDurableAndCannotBeDowngradedOnReconstruction() = fixture { f ->
        val first = f.client(); first.prepare(f.server.binding)
        f.server.untypedError = true
        assertTrue(first.execute() is PreparedDashboardOutcome.Uncertain)
        f.server.untypedError = false
        f.server.decisionInstance = "e".repeat(32)
        f.server.allowJoined = true
        val recovered = f.client(joined = true); recovered.prepare(f.server.binding)
        assertTrue(recovered.execute() is PreparedDashboardOutcome.Completed)
        assertEquals(1, f.server.joinedCalls)
        val saved = checkNotNull(f.journal().read())
        val receipt = saved.getJSONObject("active").getJSONObject("receipt")
        assertEquals(INSTANCE, receipt.getJSONObject("closure_basis").getString("provider_instance"))
        val downgraded = JSONObject(saved.toString())
        downgraded.getJSONObject("active").getJSONObject("receipt").remove("closure_basis")
        assertTrue(runCatching { f.journal().write(downgraded) }.isFailure)
        val replay = f.client(); replay.prepare(f.server.binding)
        assertTrue(replay.execute() is PreparedDashboardOutcome.Completed)
        assertEquals(1, f.server.joinedCalls)
        assertEquals(1, f.server.removals)
    }

    @Test fun malformedJoinedBasisDoesNotReleaseUnknownOriginalOperation() = fixture { f ->
        val client = f.client(joined = true); client.prepare(f.server.binding)
        f.server.untypedError = true
        assertTrue(client.execute() is PreparedDashboardOutcome.Uncertain)
        f.server.untypedError = false
        f.server.decisionInstance = "e".repeat(32)
        f.server.allowJoined = true
        f.server.malformedJoined = true
        assertTrue(client.reconcile() is PreparedDashboardOutcome.Uncertain)
        assertTrue(checkNotNull(f.journal().read()).getJSONObject("active").getJSONObject("receipt").isNull("closure_basis"))
        assertEquals(0L, f.server.retiredThrough)
    }

    @Test fun nextRemovalKeepsNamespaceAndAdvancesOnlyAfterAcknowledgedTerminal() = fixture { f ->
        val first = f.client(); first.prepare(f.server.binding); assertTrue(first.execute() is PreparedDashboardOutcome.Completed)
        val namespace = checkNotNull(f.journal().read()).getString("namespace")
        first.acknowledgeAndRetire()
        f.server.binding = binding("second-registration")
        val second = f.client(); second.prepare(f.server.binding)
        val next = checkNotNull(f.journal().read())
        assertEquals(namespace, next.getString("namespace"))
        assertEquals(2L, next.getJSONObject("active").getLong("sequence"))
        assertEquals(1L, next.getLong("acknowledged_through"))
        assertEquals(1L, f.server.retiredThrough)
    }

    @Test fun reconstructedLedgerRejectsMissingAcknowledgedPredecessors() {
        for (active in listOf(true, false)) fixture { f ->
            f.client().prepare(f.server.binding)
            val file = File(f.root, "managed-app-removals-v1").listFiles()!!.single { it.extension == "json" }
            val malformed = JSONObject(file.readText()).put("next_sequence", 9L)
            if (active) malformed.getJSONObject("active").put("sequence", 8L)
            else malformed.put("active", JSONObject.NULL)
            file.writeText(malformed.toString())
            assertTrue(runCatching { f.client().prepare(f.server.binding) }.isFailure)
            assertEquals(listOf("get_app_registration_binding"), f.server.names)
            assertEquals(0L, f.server.retiredThrough)
        }
    }

    @Test fun existingDirectoryStillRequiresParentSyncAfterAnEarlierCreationFailure() = fixture { f ->
        assertTrue(runCatching {
            ManagedRemovalJournal(f.context, ACCOUNT, APP) { directory ->
                VpnJournalStorage.syncDirectory(directory)
                if (directory == f.root) throw IOException("Parent sync completion failed")
            }
        }.isFailure)
        assertTrue(File(f.root, "managed-app-removals-v1").isDirectory)
        val synced = mutableListOf<File>()
        val reconciled = ManagedRemovalJournal(f.context, ACCOUNT, APP) { directory ->
            VpnJournalStorage.syncDirectory(directory); synced += directory
        }
        assertEquals(listOf(File(f.root, "managed-app-removals-v1"), f.root), synced)
        f.client(reconciled).prepare(f.server.binding)
        assertEquals(0, f.server.removals)
    }

    @Test fun actorRecoversLostUnregisterWithoutReplayingActionOrReleasingLeaseEarly() = fixture { f ->
        actor(f) { actor ->
            f.server.loseUnregister = true
            assertTrue(actor.removal.submit(actor.owner, IDENTITY, actor.epoch, actor.token, actor.review()))
            actor.await { actor.owner.snapshot().dashboard.canRetryCleanup }
            assertEquals(0, actor.releases.get())
            assertEquals(1, f.server.removals)
            assertTrue(actor.owner.retryDashboardCleanup(IDENTITY, actor.epoch))
            actor.await { actor.owner.snapshot().dashboard.operation == null }
            assertEquals(1, actor.stops.get())
            assertEquals(1, actor.releases.get())
            assertEquals(1, f.server.removals)
        }
    }

    @Test fun actorRetainsLeaseUntilNativeJoinedAuthorityActuallyReturns() = fixture { f ->
        actor(f, joined = true) { actor ->
            f.server.untypedError = true
            assertTrue(actor.removal.submit(actor.owner, IDENTITY, actor.epoch, actor.token, actor.review()))
            actor.await { actor.owner.snapshot().dashboard.canRetryCleanup }
            f.server.untypedError = false
            f.server.decisionInstance = "e".repeat(32)
            assertTrue(actor.owner.retryDashboardCleanup(IDENTITY, actor.epoch))
            actor.await { actor.owner.snapshot().dashboard.canRetryCleanup }
            assertEquals(0, actor.releases.get())
            f.server.allowJoined = true
            assertTrue(actor.owner.retryDashboardCleanup(IDENTITY, actor.epoch))
            actor.await { actor.owner.snapshot().dashboard.operation == null }
            assertEquals(1, actor.releases.get())
            assertEquals(1, actor.stops.get())
            assertEquals(1, f.server.removals)
        }
    }

    @Test fun actorRetirementRetryNeverRepeatsSuccessfullyReleasedManagedLease() = fixture { f ->
        actor(f) { actor ->
            f.server.failRetire = true
            assertTrue(actor.removal.submit(actor.owner, IDENTITY, actor.epoch, actor.token, actor.review()))
            actor.await { actor.owner.snapshot().dashboard.canRetryCleanup }
            assertEquals(1, actor.releases.get())
            assertTrue(checkNotNull(f.journal().read()).isNull("active"))
            assertTrue(actor.owner.retryDashboardCleanup(IDENTITY, actor.epoch))
            actor.await { actor.owner.snapshot().dashboard.operation == null }
            assertEquals(1, actor.releases.get())
            assertEquals(1, actor.stops.get())
            assertEquals(1, f.server.removals)
            assertEquals(1L, f.server.retiredThrough)
        }
    }

    @Test fun startupDiscoversAbsentAppAndNewAccountOwnerRecoversLostAppliedReceipt() = fixture { f ->
        val original = f.client(); original.prepare(f.server.binding)
        f.server.loseUnregister = true
        assertTrue(original.execute() is PreparedDashboardOutcome.Uncertain)
        assertFalse(f.server.registrationPresent)
        val requestsBefore = f.server.names.toList()
        actor(f) { actor -> recovery(f, actor) { recovery ->
            assertFalse(recovery.model.canStartRemoval(ACCOUNT, actor.epoch))
            recovery.bind()
            actor.await { recovery.model.state.value.scanned }
            assertEquals(requestsBefore, f.server.names)
            val row = recovery.model.state.value.rows.single()
            assertEquals(APP, row.appId)
            assertEquals(" Sample ", row.displayName)
            assertTrue(recovery.model.recover(actor.token, row))
            actor.await { actor.owner.snapshot().dashboard.operation == null && recovery.model.state.value.allowsNewRemoval }
            assertEquals(1, f.server.removals)
            assertEquals(0, f.server.cancellations)
            assertEquals(0, actor.stops.get())
            assertEquals(0, actor.releases.get())
            assertFalse(f.server.registrationPresent)
            assertTrue(checkNotNull(f.journal().read()).isNull("active"))
            assertEquals(1L, f.server.retiredThrough)
        } }
    }

    @Test fun discoveredOldIntentCancelsWithoutReviewingOrStoppingReplacementRegistration() = fixture { f ->
        f.client().prepare(f.server.binding)
        f.server.binding = binding("replacement-registration")
        val requestsBefore = f.server.names.toList()
        actor(f) { actor -> recovery(f, actor) { recovery ->
            recovery.bind(); actor.await { recovery.model.state.value.scanned }
            assertEquals(requestsBefore, f.server.names)
            assertTrue(recovery.model.recover(actor.token, recovery.model.state.value.rows.single()))
            actor.await { actor.owner.snapshot().dashboard.operation == null && recovery.model.state.value.allowsNewRemoval }
            assertEquals(0, actor.stops.get())
            assertEquals(0, f.server.removals)
            assertEquals(1, f.server.cancellations)
            assertTrue(f.server.registrationPresent)
            assertEquals("replacement-registration", f.server.binding.getString("registration_revision"))
            assertEquals(1, f.server.names.count { it == "get_app_registration_binding" })
        } }
    }

    @Test fun discoveryDoesNotCreateMissingRootAndReadinessIsExactOwnerBound() = fixture { f ->
        actor(f) { actor -> recovery(f, actor) { recovery ->
            assertFalse(recovery.model.canStartRemoval(ACCOUNT, actor.epoch))
            recovery.bind(); actor.await { recovery.model.state.value.scanned }
            assertTrue(recovery.model.canStartRemoval(ACCOUNT, actor.epoch))
            assertFalse(recovery.model.canStartRemoval(ACCOUNT, actor.epoch + 1))
            assertFalse(File(f.root, "managed-app-removals-v1").exists())
            assertTrue(f.server.names.isEmpty())
            recovery.model.bind(null, actor.epoch + 1)
            assertFalse(recovery.model.state.value.allowsNewRemoval)
            assertFalse(recovery.model.canStartRemoval(ACCOUNT, actor.epoch))
        } }
    }

    @Test fun malformedExistingJournalIsPreservedAndBlocksNewRemovalUntilExplicitRescan() = fixture { f ->
        f.client().prepare(f.server.binding)
        val file = File(f.root, "managed-app-removals-v1").listFiles()!!.single()
        val saved = file.readBytes()
        file.writeText("{malformed")
        val malformed = file.readBytes()
        actor(f) { actor -> recovery(f, actor) { recovery ->
            recovery.bind(); actor.await { !recovery.model.state.value.scanning }
            assertNotNull(recovery.model.state.value.error)
            assertFalse(recovery.model.state.value.allowsNewRemoval)
            val requestsBefore = f.server.names.toList()
            assertTrue(runCatching { actor.review() }.isFailure)
            assertFalse(actor.removal.submit(actor.owner, IDENTITY, actor.epoch, actor.token, APP) {
                error("Blocked removal must never dispatch")
            })
            assertEquals(requestsBefore, f.server.names)
            assertArrayEquals(malformed, file.readBytes())
            file.writeBytes(saved)
            assertTrue(recovery.model.refresh())
            actor.await { recovery.model.state.value.scanned }
            assertEquals(1, recovery.model.state.value.rows.size)
            assertNull(recovery.model.state.value.error)
            assertFalse(recovery.model.state.value.allowsNewRemoval)
        } }
    }

    @Test fun ancestorAliasKeepsRemovalJournalAndDiscoveryAtTheSameOwnedRoot() = fixture { f ->
        val physical = File(f.root, "physical").apply { check(mkdir()) }
        val root = File(physical, "no_backup").apply { check(mkdir()) }
        val alias = File(f.root, "platform-alias")
        Files.createSymbolicLink(alias.toPath(), physical.toPath())
        fun context(path: File) = object : ContextWrapper(f.context) {
            override fun getNoBackupFilesDir() = path
        }
        val aliased = context(File(alias, "no_backup"))
        val direct = context(root)
        val journal = ManagedRemovalJournal(aliased, ACCOUNT, APP)
        f.client(journal).prepare(f.server.binding)
        val file = File(root, "managed-app-removals-v1").listFiles()!!.single()
        val bytes = file.readBytes()
        val original = checkNotNull(journal.read())
        assertTrue(sameRemovalJson(original, checkNotNull(ManagedRemovalJournal(direct, ACCOUNT, APP).read())))
        val rows = ManagedRemovalJournal.discover(aliased, ACCOUNT)
        assertEquals(1, rows.size)
        val directRows = ManagedRemovalJournal.discover(direct, ACCOUNT)
        assertEquals(1, directRows.size)
        val aliasedRow = rows.single()
        val directRow = directRows.single()
        assertEquals(aliasedRow.accountId, directRow.accountId)
        assertEquals(aliasedRow.appId, directRow.appId)
        assertEquals(aliasedRow.displayName, directRow.displayName)
        assertEquals(aliasedRow.id, directRow.id)
        assertEquals(aliasedRow.providerGeneration, directRow.providerGeneration)
        assertTrue(aliasedRow.matches(original))
        assertTrue(directRow.matches(original))
        assertArrayEquals(bytes, file.readBytes())
        assertEquals(listOf("get_app_registration_binding"), f.server.names)
        assertEquals(0, f.server.removals)
    }

    @Test fun discoveryReadsCompleteStagingWithoutPromotingAndFiltersAccount() = fixture { f ->
        f.client().prepare(f.server.binding)
        val file = File(f.root, "managed-app-removals-v1").listFiles()!!.single()
        val staged = File(file.path + ".next")
        assertTrue(file.renameTo(staged))
        val bytes = staged.readBytes()
        assertEquals(1, ManagedRemovalJournal.discover(f.context, ACCOUNT).size)
        assertTrue(ManagedRemovalJournal.discover(f.context, "d".repeat(64)).isEmpty())
        assertFalse(file.exists())
        assertArrayEquals(bytes, staged.readBytes())
        assertEquals(listOf("get_app_registration_binding"), f.server.names)
        val row = ManagedRemovalJournal.discover(f.context, ACCOUNT).single()
        val recovery = f.client()
        recovery.restore(row)
        assertTrue(file.exists())
        assertFalse(staged.exists())
        assertTrue(recovery.reconcile() is PreparedDashboardOutcome.Completed)
        assertEquals(0, f.server.removals)
    }

    @Test fun staleDiscoveredRowCannotAdoptANewerJournalOperation() = fixture { f ->
        val original = f.client(); original.prepare(f.server.binding)
        val row = ManagedRemovalJournal.discover(f.context, ACCOUNT).single()
        assertTrue(original.reconcile() is PreparedDashboardOutcome.Completed)
        original.acknowledgeAndRetire()
        f.client().prepare(f.server.binding)
        val requestsBefore = f.server.names.toList()
        actor(f) { actor ->
            val submission = checkNotNull(actor.removal.recover(actor.owner, IDENTITY, actor.epoch, actor.token, row))
            actor.await { submission.completion.isDone && actor.owner.snapshot().dashboard.operation == null }
            assertTrue(submission.completion.isCompletedExceptionally)
            assertEquals(requestsBefore, f.server.names)
            assertEquals(0, actor.stops.get())
            assertEquals(2L, checkNotNull(f.journal().read()).getJSONObject("active").getLong("sequence"))
        }
    }

    @Test fun recoveryRetainsUnknownOriginalProofAcrossUiDetachWithoutDuplicateDispatch() = fixture { f ->
        val original = f.client(); original.prepare(f.server.binding)
        f.server.untypedError = true
        assertTrue(original.execute() is PreparedDashboardOutcome.Uncertain)
        f.server.untypedError = false; f.server.decisionInstance = "e".repeat(32)
        actor(f, joined = true) { actor -> recovery(f, actor) { recovery ->
            recovery.bind(); actor.await { recovery.model.state.value.scanned }
            val row = recovery.model.state.value.rows.single()
            assertTrue(recovery.model.recover(actor.token, row))
            actor.await { actor.owner.snapshot().dashboard.canRetryCleanup }
            actor.owner.detachDashboardUi(actor.token)
            recovery.model.bind(IDENTITY, actor.epoch)
            assertSame(row, recovery.model.state.value.active)
            assertFalse(recovery.model.recover(actor.token, row))
            assertFalse(recovery.model.refresh())
            assertEquals(0L, f.server.retiredThrough)
            assertEquals(0, actor.stops.get())
            f.server.allowJoined = true
            assertTrue(actor.owner.retryDashboardCleanup(IDENTITY, actor.epoch))
            actor.await { actor.owner.snapshot().dashboard.operation == null && recovery.model.state.value.allowsNewRemoval }
            assertEquals(1, f.server.removals)
            assertEquals(0, actor.releases.get())
        } }
    }

    @Test fun lateScanFromOldAccountCannotReplaceCurrentReadinessOrRows() = fixture { f ->
        f.client().prepare(f.server.binding)
        val rows = ManagedRemovalJournal.discover(f.context, ACCOUNT)
        val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
        val started = CompletableDeferred<Unit>(); val finish = CompletableDeferred<Unit>()
        val other = Identity(true, "d".repeat(64))
        val model = ManagedRemovalRecoveryModel(object : ManagedRemovalRecoveryGateway {
            override suspend fun discover(owner: ManagedRemovalRecoveryOwner): List<ManagedRemovalRecoveryRow> {
                if (owner.accountId == ACCOUNT) { started.complete(Unit); finish.await(); return rows }
                return emptyList()
            }
            override fun recover(owner: ManagedRemovalRecoveryOwner, uiToken: Any, row: ManagedRemovalRecoveryRow): ManagedRemovalRecoverySubmission? = error("No recovery admitted")
        }, scope)
        try {
            model.bind(IDENTITY, 1)
            runBlocking { withTimeout(5_000) { started.await() } }
            model.bind(other, 2)
            val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5)
            while (!model.state.value.scanned) { check(System.nanoTime() < deadline); Thread.sleep(1) }
            finish.complete(Unit)
            runBlocking { withTimeout(5_000) { scope.coroutineContext.job.children.toList().forEach { it.join() } } }
            assertEquals(ManagedRemovalRecoveryOwner(other.publicId, 2), model.state.value.owner)
            assertTrue(model.state.value.rows.isEmpty())
            assertTrue(model.canStartRemoval(other.publicId, 2))
            assertFalse(model.canStartRemoval(ACCOUNT, 1))
        } finally { runBlocking { scope.coroutineContext.job.cancelAndJoin() } }
    }

    private class Recovery(f: Fixture, private val actor: Actor) : AutoCloseable {
        private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
        val model = ManagedRemovalRecoveryModel(object : ManagedRemovalRecoveryGateway {
            override suspend fun discover(owner: ManagedRemovalRecoveryOwner): List<ManagedRemovalRecoveryRow> {
                check(actor.owner.snapshot().identity?.publicId == owner.accountId && actor.owner.snapshot().accountGeneration == owner.accountGeneration)
                return ManagedRemovalJournal.discover(f.context, owner.accountId)
            }
            override fun recover(owner: ManagedRemovalRecoveryOwner, uiToken: Any, row: ManagedRemovalRecoveryRow) =
                actor.removal.recover(actor.owner, IDENTITY, owner.accountGeneration, uiToken, row)
        }, scope)
        init { actor.removal.newRemovalAllowed = { identity, generation -> model.canStartRemoval(identity.publicId, generation) } }
        fun bind() = model.bind(IDENTITY, actor.epoch)
        override fun close() { runBlocking { scope.coroutineContext.job.cancelAndJoin() } }
    }
    private fun recovery(f: Fixture, actor: Actor, block: (Recovery) -> Unit) = Recovery(f, actor).use(block)

    private class Fixture {
        val root = Files.createTempDirectory("managed-removal-test").toFile()
        val context = object : ContextWrapper(RuntimeEnvironment.getApplication()) {
            override fun getNoBackupFilesDir() = root
        }
        val server = Server()
        fun journal(): RemovalJournal = ManagedRemovalJournal(context, ACCOUNT, APP)
        fun client(store: RemovalJournal = journal(), provider: String = PROVIDER, joined: Boolean = false) =
            ManagedRemovalOperation(ACCOUNT, APP, provider, store, server::request,
                joinedFence = if (joined) server::joined else null)
    }
    private class Server {
        var registrationPresent = true
        var binding = binding()
            set(value) { field = value; registrationPresent = true }
        var loseUnregister = false
        var untypedError = false
        var wrongReceipt = false
        var failRetire = false
        var decisionInstance = INSTANCE
        var allowJoined = false
        var malformedJoined = false
        var joinedCalls = 0
        var removals = 0
        var cancellations = 0
        var retiredThrough = 0L
        val names = mutableListOf<String>()
        private val receipts = mutableMapOf<String, JSONObject>()
        @Synchronized fun joined(id: JSONObject, expected: JSONObject, dispatch: RemovalDispatch): JSONObject {
            check(dispatch != RemovalDispatch.Preparation)
            joinedCalls++
            check(allowJoined) { "Actual original Provider join authority is unavailable" }
            val value = checkNotNull(receipts[id.toString()])
            check(sameRemovalJson(value.getJSONObject("expected"), expected))
            value.put("closure_basis", JSONObject().put("kind", "joined_original_provider")
                .put("provider_instance", expected.getString("provider_instance"))
                .put("retirement_id", if (malformedJoined) 0L else 7L))
            return reply("app_unregister_operation", JSONObject(value.toString()))
        }
        @Synchronized fun request(request: JSONObject, dispatch: RemovalDispatch, provider: String?): JSONObject {
            val name = request.getString("operation"); names += name
            if (name == "get_app_registration_binding") {
                assertEquals(RemovalDispatch.Preparation, dispatch)
                assertNotNull(provider)
                return reply("app_registration_binding", if (registrationPresent) JSONObject(binding.toString()) else JSONObject.NULL)
            }
            if (name == "retire_app_unregister_through") {
                if (failRetire) { failRetire = false; throw IOException("Retirement reply lost") }
                retiredThrough = request.getLong("through")
                return reply("applied", JSONObject.NULL)
            }
            val id = request.getJSONObject("operation_id")
            val key = id.toString()
            when (name) {
                "get_app_unregister_operation" -> assertNull(provider)
                "unregister_app_idempotent" -> {
                    assertEquals(RemovalDispatch.Action, dispatch)
                    assertNotNull(provider)
                    removals++
                    if (untypedError) return reply("error", JSONObject().put("code", "storage").put("message", "unknown commit"))
                    receipts[key] = receipt(id, request.getJSONObject("expected"), "applied").put("decision_provider_instance", decisionInstance)
                    registrationPresent = false
                    if (loseUnregister) { loseUnregister = false; throw IOException("Unregister reply lost") }
                }
                "cancel_app_unregister_operation" -> {
                    assertNull(provider)
                    cancellations++
                    receipts.putIfAbsent(key, receipt(id, request.getJSONObject("expected"), "cancelled").put("decision_provider_instance", decisionInstance))
                }
                else -> error("Unexpected request $name")
            }
            val value = receipts[key]?.let { JSONObject(it.toString()) }
            if (wrongReceipt && value != null) value.getJSONObject("operation_id").put("sequence", id.getLong("sequence") + 1)
            return reply("app_unregister_operation", value ?: JSONObject.NULL)
        }
    }
    private class Actor(private val f: Fixture, joined: Boolean) : AutoCloseable {
        val worker = AtomicReference<Thread>()
        val cleanup = AtomicReference<Thread>()
        val owner = AccountOperationOwner(bootstrap = { worker.set(Thread.currentThread()); IDENTITY },
            signedOut = Identity(false), dispatch = { it() })
        val token = Any()
        val epoch: Long
        val stops = AtomicInteger()
        val releases = AtomicInteger()
        @Volatile var provider = PROVIDER
        val removal = ManagedAppRemoval { _, _ ->
            cleanup.set(Thread.currentThread())
            ManagedRemovalRuntime(provider) { _, onOwned ->
                stops.incrementAndGet(); onOwned(ManagedRemovalLease { releases.incrementAndGet() })
            }
        }.also { removal ->
            removal.operations = { _, _, _, _, provider ->
                cleanup.set(Thread.currentThread())
                f.client(provider = provider, joined = joined)
            }
            removal.reviews = { account, identity, generation, appId ->
                account.executeBuiltin(eligible = { it.identity == identity && it.accountGeneration == generation }) {
                    AppRemovalReview.fromBinding(identity.publicId, generation, provider, appId,
                        f.server.request(JSONObject().put("operation", "get_app_registration_binding"),
                            RemovalDispatch.Preparation, provider).getJSONObject("data"))
                }
            }
        }
        init {
            check(owner.reconcile())
            await { owner.snapshot().identity == IDENTITY && owner.snapshot().operation == null }
            epoch = owner.snapshot().accountGeneration
            owner.attachDashboardUi(token, IDENTITY, epoch)
        }
        fun review(): AppRemovalReview = runBlocking { removal.review(owner, IDENTITY, epoch, APP) }
        fun await(predicate: () -> Boolean) {
            val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5)
            while (!predicate()) { check(System.nanoTime() < deadline); Thread.sleep(1) }
        }
        override fun close() {
            await { !owner.snapshot().dashboard.cleanupRunning }
            if (owner.snapshot().dashboard.canRetryCleanup) {
                f.server.wrongReceipt = false; f.server.untypedError = false; f.server.failRetire = false
                f.server.allowJoined = true; f.server.malformedJoined = false
                check(owner.retryDashboardCleanup(IDENTITY, epoch))
                await { owner.snapshot().dashboard.operation == null }
            }
            owner.close()
            listOfNotNull(worker.get(), cleanup.get()).distinct().forEach { it.join(5_000); check(!it.isAlive) }
        }
    }
    private fun actor(f: Fixture, joined: Boolean = false, block: (Actor) -> Unit) = Actor(f, joined).use(block)
    private fun fixture(block: (Fixture) -> Unit) {
        val f = Fixture()
        try { block(f) } finally { check(f.root.deleteRecursively()) }
    }
    companion object {
        private val ACCOUNT = "a".repeat(64)
        private val PROVIDER = "c".repeat(64)
        private val INSTANCE = "b".repeat(32)
        private const val APP = "sample.app"
        private val IDENTITY = Identity(true, ACCOUNT)
        private fun binding(revision: String = "opaque/original:revision", instance: String = INSTANCE) =
            JSONObject().put("account_public_key", ACCOUNT).put("provider_instance", instance)
                .put("registration_revision", revision).put("app", JSONObject().put("id", APP)
                    .put("display_name", " Sample ").put("protocols", JSONArray().put("sample.v2").put("sample.v1")))
        private fun receipt(id: JSONObject, expected: JSONObject, kind: String) = JSONObject()
            .put("operation_id", JSONObject(id.toString())).put("expected", JSONObject(expected.toString()))
            .put("decision_provider_instance", expected.getString("provider_instance"))
            .put("outcome", JSONObject().put("kind", kind))
        private fun reply(result: String, data: Any) = JSONObject().put("result", result).put("data", data)
    }
}
