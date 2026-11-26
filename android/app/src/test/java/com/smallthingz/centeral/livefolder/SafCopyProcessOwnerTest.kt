package com.smallthingz.centeral.livefolder

import android.app.Activity
import android.app.Application
import android.content.Context
import android.content.ContextWrapper
import java.io.File
import java.io.FileDescriptor
import android.os.CancellationSignal
import android.os.Looper
import android.system.Os
import android.system.StructStat
import com.smallthingz.centeral.transfer.TransferForegroundSession
import com.smallthingz.centeral.transfer.DirectoryChannelShadowBlockGuardOs
import com.smallthingz.centeral.transfer.DirectoryChannelShadowLinux
import java.util.UUID
import java.util.concurrent.CompletableFuture
import java.util.concurrent.CountDownLatch
import java.util.concurrent.FutureTask
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.Implementation
import org.robolectric.annotation.Implements
import org.robolectric.annotation.LooperMode

/** Real retained Jobs and foreground lease callbacks, scripted native receipts only.
 * These cases do not establish JNI, remote closure, or SAF grant/write success. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, manifest = Config.NONE,
    shadows = [DirectoryChannelShadowLinux::class, DirectoryChannelShadowBlockGuardOs::class])
@LooperMode(LooperMode.Mode.PAUSED)
class SafCopyProcessOwnerTest {
    /** Real shared factory-order boundary and journal; no Draft or JNI execution is inferred. */
    @Test
    @Config(shadows = [CopyStartupJournalDirectoryShadow::class, DirectoryChannelShadowBlockGuardOs::class])
    fun independentJournalInitializationUsesTheOwnersInitialInventoryBeforePublication() {
        val identity = SafExportOwner("a".repeat(64), 7, "b".repeat(64), SHARED_FOLDERS_APP,
            "c".repeat(64), UUID.randomUUID().toString().replace("-", ""))
        val binding = JSONObject().put("owner", identity.json()).put("target", JSONObject.NULL)
            .put("operation", JSONObject().put("namespace", identity.nonce).put("sequence", 1)).toString()
        val threads = mutableListOf<Thread>()
        val journals = mutableListOf<SafRequesterJournal>()
        var initializer: FutureTask<Unit>? = null
        var journal: SafRequesterJournal? = null
        var pause: CopyStartupJournalPause? = null
        var fixture: Fixture? = null
        var primary: Throwable? = null
        val admissionChecks = AtomicInteger()
        fun <T> runOwned(body: () -> T): T {
            val task = FutureTask { body() }
            val thread = Thread(task, "owned-requester-inventory")
            threads += thread; thread.start(); thread.join(5_000)
            check(!thread.isAlive && task.isDone) { "Original owned inventory thread has not joined" }
            return task.get()
        }
        fun readOwned(context: Context) = runOwned { SafCopyColdInventoryReader.read(context) }
        try {
            val f = Fixture({}, prepareInitial = { context, initial ->
                val retained = SafRequesterJournal(context, binding).also { journal = it; journals += it }
                val gate = CopyStartupJournalPause(File(context.noBackupFilesDir,
                    "shared-folders-requester-preparing-${identity.nonce}").path)
                pause = gate; CopyStartupJournalDirectoryShadow.pause = gate
                // This is the exact production function called by both NativeFolderRequester factories.
                val task = FutureTask {
                    initial.initializeRequester(retained) {
                        admissionChecks.incrementAndGet()
                        check(!File(context.noBackupFilesDir, "shared-folders-requesters-v1").exists())
                    }
                    Unit
                }.also { initializer = it }
                val thread = Thread(task, "owned-requester-initializer")
                threads += thread; thread.start()
                check(gate.entered.await(5, TimeUnit.SECONDS)) { "Original initializer never reached the selected boundary" }
            }).also { fixture = it }
            // The actual owner consumes the prior shared baseline while a new writer is held.
            f.awaitInventory(); f.awaitCondition { f.owner.snapshot().captureTasksCompleted }
            val observed = f.owner.snapshot()
            val baseline = observed.coldInventory
            assertEquals(2, admissionChecks.get())
            assertEquals(SafCopyColdStatus.Observed, baseline.status)
            assertTrue(baseline.entries.isEmpty()); assertFalse(baseline.admissionBlocked)
            assertEquals(0, baseline.settledHistoricalRecords); assertTrue(observed.admissionReady)
            val overlap = readOwned(f.context)
            assertEquals(SafCopyColdStatus.Observed, overlap.status)
            assertFalse(overlap.admissionBlocked)
            assertTrue(overlap.entries.isEmpty())
            assertTrue(observed.operations.isEmpty() && f.ports.isEmpty())
            val directory = File(f.context.noBackupFilesDir, "shared-folders-requesters-v1/${identity.nonce}")
            val staging = File(f.context.noBackupFilesDir, "shared-folders-requester-preparing-${identity.nonce}")
            assertFalse(directory.exists())
            assertTrue(staging.isDirectory)
            assertEquals(setOf("receipt.json", "owner.lock"), checkNotNull(staging.list()).toSet())
            val originalDirectory = Os.lstat(staging.path)
            // initialize holds the journal monitor: release and join before inspecting or closing it.
            checkNotNull(pause).release.countDown()
            threads.forEach { it.join(35_000); check(!it.isAlive) { "Original owned thread has not joined" } }
            checkNotNull(initializer).get()
            assertFalse(staging.exists())
            val descriptor = checkNotNull(checkNotNull(pause).descriptor.get())
            assertTrue(DirectoryChannelShadowLinux.closeWasRecorded(descriptor))
            assertFalse(DirectoryChannelShadowLinux.channelIsOpen(descriptor))
            assertTrue(checkNotNull(journal).isHealthy())
            val prepared = readOwned(f.context)
            assertEquals(SafCopyColdStatus.Observed, prepared.status)
            assertEquals(SafCopyColdDebt(SafCopyColdKind.Requester, identity.nonce, SafCopyColdReason.Unsettled), prepared.entries.single())
            assertTrue(prepared.admissionBlocked)
            assertSame(baseline, f.owner.snapshot().coldInventory)
            assertTrue(f.owner.snapshot().admissionReady)
            checkNotNull(journal).closeWithoutNativeEffect()
            assertTrue(checkNotNull(journal).noEffectClosureRecorded())
            val receipt = File(directory, "receipt.json").readBytes()
            val fresh = readOwned(f.context)
            assertEquals(SafCopyColdStatus.Observed, fresh.status)
            assertTrue(fresh.entries.isEmpty()); assertFalse(fresh.admissionBlocked)
            assertEquals(1, fresh.settledHistoricalRecords)
            assertArrayEquals(receipt, File(directory, "receipt.json").readBytes())
            val retainedDirectory = Os.lstat(directory.path)
            assertEquals(originalDirectory.st_dev, retainedDirectory.st_dev)
            assertEquals(originalDirectory.st_ino, retainedDirectory.st_ino)
            val stillCached = f.owner.snapshot()
            assertSame(baseline, stillCached.coldInventory)
            assertEquals(SafCopyColdStatus.Observed, stillCached.coldInventory.status)
            assertTrue(stillCached.admissionReady)
            assertTrue(stillCached.operations.isEmpty() && f.ports.isEmpty())
            assertEquals(0, f.promotions.get()); assertEquals(0, f.demotions.get())

            // A stopped/replaced caller after the shared read must not create a journal.
            val refusedContext = object : ContextWrapper(f.context) {
                override fun getNoBackupFilesDir() = File(f.owned, "refused-private").also { it.mkdirs() }
            }
            val refusedJournal = SafRequesterJournal(refusedContext, binding).also { journals += it }
            val refusedInitial = SafCopyInitialInventory(refusedContext)
            val refusedChecks = AtomicInteger()
            runOwned {
                assertThrows(IllegalStateException::class.java) {
                    refusedInitial.initializeRequester(refusedJournal) {
                        if (refusedChecks.incrementAndGet() == 2) error("Original caller admission ended")
                    }
                }
            }
            refusedJournal.closeWithoutNativeEffect()
            assertEquals(2, refusedChecks.get())
            assertFalse(File(refusedContext.noBackupFilesDir, "shared-folders-requesters-v1").exists())
            assertFalse(refusedJournal.noEffectClosureRecorded())

            // The same initial result must not be rebound to a replacement private root.
            val originalRoot = refusedContext.noBackupFilesDir
            val retainedRoot = File(f.owned, "refused-original")
            check(originalRoot.renameTo(retainedRoot)); check(originalRoot.mkdir())
            val changedRoot = runOwned { assertThrows(IllegalStateException::class.java) { refusedInitial.read() } }
            check(originalRoot.delete()); check(retainedRoot.renameTo(originalRoot))
            val stillRefused = runOwned { assertThrows(IllegalStateException::class.java) { refusedInitial.read() } }
            assertSame(changedRoot, stillRefused)
            assertTrue(f.ports.isEmpty() && f.owner.snapshot().operations.isEmpty())
        } catch (failure: Throwable) { primary = failure; throw failure }
        finally {
            // Also covers Fixture.prepare/await failure: never close the synchronized journal first.
            pause?.release?.countDown()
            try {
                var cleanupFailure: Throwable? = null
                fun retainFailure(failure: Throwable) {
                    val previous = cleanupFailure
                    if (previous == null) cleanupFailure = failure else if (previous !== failure) previous.addSuppressed(failure)
                }
                for (thread in threads) try {
                    thread.join(35_000)
                    check(!thread.isAlive) { "Unresolved owned thread; retain its fixture tree" }
                } catch (failure: Throwable) { retainFailure(failure) }
                val threadsJoined = threads.none { it.isAlive }
                if (threadsJoined) {
                    CopyStartupJournalDirectoryShadow.pause = null
                    try { initializer?.let {
                        check(it.isDone) { "Original initialization task never completed" }
                        it.get()
                    } } catch (failure: Throwable) { retainFailure(failure) }
                    for (retained in journals) try { retained.closeWithoutNativeEffect() }
                        catch (failure: Throwable) { retainFailure(failure) }
                }
                // An initialization/close error must not skip the retained owner's independent joins.
                fixture?.let { f ->
                    try {
                        val closure = f.wait(f.owner.settleAll(5_000))
                        assertTrue(closure.settled)
                        assertTrue(closure.snapshot.captureTasksCompleted && closure.snapshot.operations.isEmpty())
                        assertTrue(f.ports.isEmpty()); assertEquals(0, f.promotions.get()); assertEquals(0, f.demotions.get())
                    } catch (failure: Throwable) { retainFailure(failure) }
                    if (threadsJoined && cleanupFailure == null) check(f.owned.deleteRecursively())
                } // A failed constructor with no retained owner remains preserved, never presumed closed.
                cleanupFailure?.let { throw it }
            } catch (cleanup: Throwable) { if (primary != null) primary.addSuppressed(cleanup) else throw cleanup }
        }
    }

    @Test fun originalCatalogBrowseAcknowledgmentAndPickerCancellationNeverOpenCopyOrRelaunch() = fixture { f ->
        val catalog = f.catalog()
        assertTrue(catalog.admissionOpen)
        val opened = f.browseOwner()
        val context = requireNotNull(opened.context)
        val port = f.ports.getValue(opened.owner.nonce)
        val operation = JSONObject().put("kind", "browse").put("operation", JSONObject()
            .put("kind", "list").put("directory", "original-directory").put("cursor", JSONObject.NULL))
        val received = f.wait(f.owner.browse(opened.operationId, context, operation, 5_000))
        assertTrue(port.acks.isEmpty())
        assertThrows(IllegalStateException::class.java) {
            f.owner.prepareCopy(opened.operationId, context, received.revision, "original-directory", "original-item", "text/plain", "file.txt", 5_000)
        }
        val acknowledged = f.wait(f.owner.acknowledgeBrowse(opened.operationId, context, 1, 5_000))
        assertEquals(listOf(1L), port.acks)
        assertThrows(IllegalStateException::class.java) {
            f.owner.prepareCopy(opened.operationId, context, acknowledged.revision, "other-directory", "original-item", "text/plain", "file.txt", 5_000)
        }
        val ready = f.wait(f.owner.prepareCopy(opened.operationId, context, acknowledged.revision,
            "original-directory", "original-item", "text/plain", "file.txt", 5_000))
        val request = requireNotNull(ready.pickerRequest)
        assertEquals(context.session, request.binding.session)
        assertEquals(0, port.copyOpen.get())
        assertFalse(ready.pickerLaunchClaimed)
        val claimed = f.wait(f.owner.claimPicker(opened.operationId, request, 5_000))
        assertTrue(claimed.pickerLaunchClaimed)
        assertThrows(IllegalStateException::class.java) { f.owner.claimPicker(opened.operationId, request, 5_000) }
        val ended = f.wait(f.owner.submitDestination(opened.operationId, request, Activity.RESULT_CANCELED, null, 5_000, 5_000))
        assertEquals(SafCopyProcessPhase.Ended, ended.phase)
        assertEquals(request, ended.pickerRequest)
        assertTrue(ended.resultSubmitted && ended.canDismiss && ended.foregroundReleased && ended.controllerTasksCompleted)
        assertFalse(ended.admissionOpen)
        assertEquals(0, port.copyOpen.get())
        assertEquals(1, port.opens)
        assertEquals(listOf(1L), port.acks)
        assertThrows(IllegalStateException::class.java) {
            f.owner.submitDestination(opened.operationId, request, Activity.RESULT_CANCELED, null, 5_000, 5_000)
        }
        assertTrue(f.owner.dismiss(opened.operationId, opened.owner, ended.revision))
    }

    @Test fun failedOpenRetainsOriginalFacadeAndRetriesOnlyItsIncompleteCleanup() = fixture { f ->
        f.catalog()
        f.failBrowseOpen = true
        f.nextClosure = FolderRequesterClosure(true, true, true, false, false)
        val failed = f.browseOwner()
        val port = f.ports.getValue(failed.owner.nonce)
        assertEquals(SafCopyProcessPhase.CleanupRequired, failed.phase)
        assertNull(failed.context)
        assertFalse(failed.canDismiss)
        val incomplete = f.wait(f.owner.reconcile(failed.operationId, failed.owner, 5_000))
        assertFalse(incomplete.canDismiss)
        assertFalse(incomplete.foregroundReleased)
        assertEquals(1, port.closes.get())
        port.closure = FolderRequesterClosure(true, true, true, false, true)
        val settled = f.wait(f.owner.reconcile(failed.operationId, failed.owner, 5_000))
        assertTrue(settled.canDismiss && settled.foregroundReleased)
        assertEquals(2, port.closes.get())
        assertEquals(1, port.opens)
        assertTrue(port.requests.isEmpty() && port.acks.isEmpty())
        assertFalse(requireNotNull(settled.requesterClosure).remoteWorkersJoined)
    }

    @Test
    @Config(shadows = [RequesterJournalDirectoryShadow::class, DirectoryChannelShadowBlockGuardOs::class])
    fun failedJournalInitializationReleasesOnlyTheLocalLeaseAndRetainsDurableDebt() {
        val f = Fixture({})
        val identity = f.identity()
        val binding = JSONObject().put("owner", identity.json()).put("target", JSONObject.NULL)
            .put("operation", JSONObject().put("namespace", identity.nonce).put("sequence", 1)).toString()
        val journal = SafRequesterJournal(f.context, binding)
        val directory = File(f.context.noBackupFilesDir, "shared-folders-requesters-v1/${identity.nonce}")
        f.catalogJournal = journal
        var primary: Throwable? = null
        try {
            f.awaitInventory()
            RequesterJournalDirectoryShadow.failDirectory = directory.parentFile!!.path
            val failed = f.wait(f.owner.openCatalog(identity, { true }, 5_000))
            val port = f.ports.getValue(identity.nonce)
            assertEquals(SafCopyProcessPhase.CleanupRequired, failed.phase)
            assertEquals("ErrnoException", failed.failureClass)
            assertTrue(failed.controllerTasksCompleted)
            assertFalse(failed.foregroundReleased || failed.canDismiss)
            assertEquals(1, f.promotions.get()); assertEquals(0, f.demotions.get())
            val descriptor = checkNotNull(RequesterJournalDirectoryShadow.failedDescriptor)
            assertTrue(DirectoryChannelShadowLinux.closeWasRecorded(descriptor))
            assertFalse(DirectoryChannelShadowLinux.channelIsOpen(descriptor))
            assertNull(journal.snapshot()); assertFalse(journal.noEffectClosureRecorded())
            assertTrue(directory.isDirectory)
            val preparedReceipt = File(directory, "receipt.json").readBytes()
            assertEquals("prepared", JSONObject(preparedReceipt.toString(Charsets.UTF_8)).getString("phase"))
            val retainedIdentity = Os.lstat(directory.path)

            fun assertRetainedDebt(view: SafCopyProcessView) {
                assertEquals(SafCopyProcessPhase.CleanupRequired, view.phase)
                assertTrue(view.controllerTasksCompleted && view.foregroundReleased)
                assertFalse(view.canDismiss || view.admissionOpen)
                assertNull(view.copyJoined); assertNull(view.pickerRequest)
                val closure = checkNotNull(view.requesterClosure)
                assertTrue(closure.nativeTaskJoined && closure.nativeOwnerAbsent)
                assertFalse(closure.journalSettled || closure.localSessionClosed || closure.durableOperationRetired || closure.remoteWorkersJoined)
                assertFalse(journal.noEffectClosureRecorded())
                assertEquals(1, f.promotions.get()); assertEquals(1, f.demotions.get())
                assertEquals(1, f.ports.size); assertSame(port, f.ports.getValue(identity.nonce))
                assertEquals(1, port.opens); assertEquals(0, port.catalogReads.get())
                assertEquals(0, port.copyOpen.get()); assertTrue(port.requests.isEmpty() && port.acks.isEmpty())
                val retained = Os.lstat(directory.path)
                assertEquals(retainedIdentity.st_dev, retained.st_dev); assertEquals(retainedIdentity.st_ino, retained.st_ino)
                assertArrayEquals(preparedReceipt, File(directory, "receipt.json").readBytes())
            }

            assertRetainedDebt(f.wait(f.owner.reconcile(identity.nonce, identity, 5_000)))
            assertEquals(1, port.closes.get())
            assertRetainedDebt(f.wait(f.owner.reconcile(identity.nonce, identity, 5_000)))
            assertEquals(2, port.closes.get())
            val current = f.owner.snapshot().operations.single()
            assertThrows(IllegalStateException::class.java) { f.owner.dismiss(identity.nonce, identity, current.revision) }
            assertThrows(IllegalStateException::class.java) { f.owner.openCatalog(f.identity(), { true }, 5_000) }
            val barrier = f.wait(f.owner.settleAll(5_000))
            assertFalse(barrier.settled)
            assertTrue(barrier.snapshot.captureTasksCompleted)
            assertRetainedDebt(barrier.snapshot.operations.single())
            assertThrows(IllegalStateException::class.java) { f.owner.transitionCompleted(barrier) }
            assertFalse(f.owner.snapshot().admissionReady)
        } catch (failure: Throwable) { primary = failure; throw failure }
        finally {
            RequesterJournalDirectoryShadow.failDirectory = null
            RequesterJournalDirectoryShadow.failedDescriptor = null
            try {
                // Join the actual retained controllers without fabricating journal settlement.
                val closure = f.wait(f.owner.settleAll(5_000))
                assertFalse(closure.settled)
                assertTrue(closure.snapshot.captureTasksCompleted)
                val operation = closure.snapshot.operations.single()
                assertTrue(operation.controllerTasksCompleted && operation.foregroundReleased)
                assertFalse(operation.canDismiss || checkNotNull(operation.requesterClosure).journalSettled)
                assertNull(operation.copyJoined); assertNull(operation.pickerRequest)
                assertEquals(1, f.demotions.get())
                assertTrue(directory.isDirectory)
                assertEquals("prepared", JSONObject(File(directory, "receipt.json").readText()).getString("phase"))
                check(f.owned.deleteRecursively()) // Only this test's known temporary tree, after owner joins.
            } catch (cleanup: Throwable) { if (primary != null) primary.addSuppressed(cleanup) else throw cleanup }
        }
    }

    @Test fun invalidationAndAccountReplacementDoNotAdmitAReplacementBrowseOrConsumeResponse() = fixture { f ->
        val catalog = f.catalog()
        val opened = f.browseOwner()
        val port = f.ports.getValue(opened.owner.nonce)
        f.owner.invalidate(opened.owner)
        val stopped = f.wait(f.owner.reconcile(opened.operationId, opened.owner, 5_000))
        assertFalse(stopped.admissionOpen)
        assertEquals(1, port.stops.get())
        assertTrue(port.requests.isEmpty())
        f.accountCurrent = false
        assertThrows(IllegalStateException::class.java) {
            f.owner.openOriginal(f.identity(), f.target, { true }, 5_000)
        }
        assertEquals(2, f.ports.size)
        assertEquals(catalog.owner, f.owner.snapshot().operations.first().owner)
    }

    @Test fun accountBarrierRetainsPendingLeaseAndPublishesClosureOnlyAfterJobsAndRelease() {
      fixture { f ->
        // Acquire posts to paused main; close admission before that callback can publish a lease.
        val opening = f.owner.openCatalog(f.identity(), { true }, 5_000)
        f.owner.closeAdmission()
        val barrier = f.owner.settleAll(5_000)
        f.wait(opening)
        val closed = f.wait(barrier)
        assertTrue(closed.settled)
        assertTrue(closed.snapshot.captureTasksCompleted)
        val entry = closed.snapshot.operations.single()
        assertTrue(entry.controllerTasksCompleted && entry.foregroundReleased && entry.canDismiss)
        assertTrue(requireNotNull(entry.requesterClosure).nativeOwnerAbsent)
        assertFalse(requireNotNull(entry.requesterClosure).localSessionClosed)
        assertTrue(f.ports.isEmpty())
        assertEquals(f.promotions.get(), f.demotions.get())
        f.owner.transitionCompleted(closed)
        assertTrue(f.owner.snapshot().operations.isEmpty())
      }
      for (adoptAccountBarrier in listOf(false, true)) fixture { f ->
        val catalog = f.catalog()
        val port = f.ports.getValue(catalog.operationId)
        val release = CountDownLatch(1)
        port.holdClose = release
        try {
            f.endForeground()
            f.awaitCondition { port.closeEntered.count == 0L }
            assertFalse(f.owner.snapshot().admissionReady)
            assertFalse(f.owner.snapshot().operations.single().controllerTasksCompleted)
            val replacement = f.startForeground()
            assertFalse(f.owner.snapshot().admissionReady)
            val adopted = if (adoptAccountBarrier) f.owner.settleAll(5_000).also {
                assertSame(it, f.owner.settleAll(5_000))
            } else null
            release.countDown()
            if (adopted != null) {
                val closed = f.wait(adopted)
                assertTrue(closed.settled)
                f.owner.foregroundStarted(replacement)
                assertFalse(f.owner.snapshot().admissionReady)
                f.owner.transitionCompleted(closed)
                assertTrue(f.owner.snapshot().admissionReady)
            } else {
                f.awaitCondition { f.owner.snapshot().admissionReady && f.owner.snapshot().operations.single().canDismiss }
                assertTrue(f.owner.snapshot().operations.single().foregroundReleased)
            }
            assertEquals(1, port.closes.get())
        } finally { release.countDown() }
      }
    }

    @Test fun coldMetadataDebtBlocksNewAdmissionWithoutReopeningOrDiscardingHistoricalRecords() {
        for (kind in listOf("prepared", "temporary", "unmarked-copy", "wrong-binding", "settled-copy", "no-native",
            "missing-receipt", "invalid-json", "unsupported-version", "invalid-version")) {
            val blocked = kind !in setOf("settled-copy", "no-native")
            var originalFiles: Map<String, List<Byte>> = emptyMap()
            fun fixtureBytes(context: Context) = context.noBackupFilesDir.walkTopDown().filter { it.isFile }
                .associate { it.relativeTo(context.noBackupFilesDir).path to it.readBytes().toList() }
            fixture(prepare = { context ->
                val owner = SafExportOwner("a".repeat(64), 7, "b".repeat(64), SHARED_FOLDERS_APP, "c".repeat(64), "d".repeat(32))
                val target = FolderRequesterTarget("e".repeat(64), "f".repeat(64), SafExportResource(SHARED_FOLDERS_APP, "resource", "1".repeat(64)), "export", 1)
                val binding = JSONObject().put("owner", owner.json()).put("target", if (kind == "no-native") JSONObject.NULL else target.json())
                    .put("operation", JSONObject().put("namespace", owner.nonce).put("sequence", 1))
                val receipt = JSONObject().put("version", 1).put("binding", binding).put("pending", JSONObject.NULL)
                    .put("phase", when (kind) { "prepared" -> "prepared"; "no-native" -> "no_native_effect"; else -> "settled" })
                    .put("local_session_closed", kind !in setOf("prepared", "no-native")).put("operation_retired", kind !in setOf("prepared", "no-native"))
                val requester = File(context.noBackupFilesDir, "shared-folders-requesters-v1/${owner.nonce}").also { check(it.mkdirs()) }
                File(requester, "receipt.json").writeText(receipt.toString())
                if (kind == "temporary") File(requester, "receipt.next").writeText("unfinished")
                when (kind) {
                    "missing-receipt" -> check(File(requester, "receipt.json").delete())
                    "invalid-json" -> File(requester, "receipt.json").writeText("{not-json")
                    "unsupported-version" -> File(requester, "receipt.json").writeText(receipt.put("version", 2).toString())
                    "invalid-version" -> File(requester, "receipt.json").writeText(receipt.put("version", "1").toString())
                }
                if (kind in setOf("unmarked-copy", "wrong-binding", "settled-copy")) {
                    val copyBinding = SafCopyBinding(owner, target.peerAccount, target.peerDevice, target.resource, "session", target.exportId, 1, "item", owner.nonce)
                    val copy = JSONObject().put("schema", 1).put("phase", "picker_cancelled").put("binding", copyBinding.json())
                    if (kind != "unmarked-copy") copy.put("process_cleanup_complete", JSONObject()
                        .put("requester_nonce", if (kind == "wrong-binding") "0".repeat(32) else owner.nonce)
                        .put("native_owner_absent", false).put("copy_worker_absent", true).put("worker_joined", false)
                        .put("descriptor_close_debt", 0).put("worker_ownership_retired", true).put("foreground_released", true))
                    val directory = File(context.noBackupFilesDir, "live-folder-copy/${owner.nonce}").also { check(it.mkdirs()) }
                    File(directory, "receipt.json").writeText(copy.toString())
                }
                originalFiles = fixtureBytes(context)
            }, expectColdDebt = blocked) { f ->
                val observed = f.owner.snapshot()
                assertEquals(if (kind == "missing-receipt") SafCopyColdStatus.Failed else SafCopyColdStatus.Observed, observed.coldInventory.status)
                assertEquals(blocked, observed.coldInventory.admissionBlocked)
                assertEquals(!blocked, observed.admissionReady)
                assertTrue(f.ports.isEmpty())
                if (blocked) {
                    assertTrue(observed.coldInventory.entries.isNotEmpty())
                    assertThrows(IllegalStateException::class.java) { f.owner.captureOwner("a".repeat(64), 7) }
                    assertThrows(IllegalStateException::class.java) { f.owner.openCatalog(f.identity(), { true }, 5_000) }
                    assertTrue(f.ports.isEmpty())
                } else assertEquals(if (kind == "settled-copy") 2 else 1, observed.coldInventory.settledHistoricalRecords)
                val expected = when (kind) {
                    "missing-receipt" -> SafCopyColdStage.RecordAttributes to SafCopyColdFailure.Missing
                    "invalid-json" -> SafCopyColdStage.Decode to SafCopyColdFailure.InvalidJson
                    "unsupported-version" -> SafCopyColdStage.Schema to SafCopyColdFailure.UnsupportedSchema
                    "invalid-version" -> SafCopyColdStage.Schema to SafCopyColdFailure.InvalidSchema
                    else -> null
                }
                if (expected != null) assertEquals(SafCopyColdDiagnostic(SafCopyColdScope.Record, expected.first, expected.second),
                    observed.coldInventory.entries.single().diagnostic)
                assertEquals(originalFiles, fixtureBytes(f.context))
            }
        }
        // Classification only: these exception objects do not simulate actual Android access denial.
        val privateText = "/private/owned-fixture/never-display-this"
        val categories = listOf(
            java.nio.file.AccessDeniedException(privateText) to SafCopyColdFailure.AccessDenied,
            SecurityException(privateText) to SafCopyColdFailure.SecurityRefused,
            java.io.IOException(privateText) to SafCopyColdFailure.Io,
            UnsupportedOperationException(privateText) to SafCopyColdFailure.UnsupportedOperation)
        for ((failure, expected) in categories) {
            val diagnostic = coldInspectionDiagnostic(SafCopyColdScope.Record, SafCopyColdStage.RecordOpen, failure)
            assertEquals(SafCopyColdDiagnostic(SafCopyColdScope.Record, SafCopyColdStage.RecordOpen, expected), diagnostic)
            assertFalse(diagnostic.toString().contains(privateText))
            val debt = coldInspectionDebt(SafCopyColdKind.Requester, "d".repeat(32), SafCopyColdScope.Record, SafCopyColdStage.RecordOpen, failure)
            assertEquals(SafCopyColdReason.Unreadable, debt.reason)
            assertEquals(diagnostic, debt.diagnostic)
            val aggregate = coldStartupFailure(failure)
            assertTrue(aggregate.admissionBlocked)
            assertEquals(SafCopyColdStatus.Failed, aggregate.status)
            assertNull(aggregate.entries.single().operationId)
            assertEquals(SafCopyColdDiagnostic(SafCopyColdScope.Inventory, SafCopyColdStage.Startup, expected), aggregate.entries.single().diagnostic)
            assertFalse(aggregate.toString().contains(privateText))
        }
        assertEquals(SafCopyColdFailure.Unexpected, coldInspectionDiagnostic(SafCopyColdScope.Record,
            SafCopyColdStage.Decode, NullPointerException(privateText)).failure)
        for ((cause, expected) in listOf(
            java.nio.file.AccessDeniedException(privateText) to SafCopyColdFailure.AccessDenied,
            java.nio.file.NoSuchFileException(privateText) to SafCopyColdFailure.Missing,
            java.io.IOException(privateText) to SafCopyColdFailure.Io)) {
            val wrapped = java.nio.file.DirectoryIteratorException(cause)
            val diagnostic = coldInspectionDiagnostic(SafCopyColdScope.Root, SafCopyColdStage.Enumeration, wrapped)
            assertEquals(SafCopyColdDiagnostic(SafCopyColdScope.Root, SafCopyColdStage.Enumeration, expected), diagnostic)
            assertFalse(diagnostic.toString().contains(privateText))
            assertEquals(SafCopyColdFailure.Unexpected, coldInspectionDiagnostic(SafCopyColdScope.Inventory,
                SafCopyColdStage.Startup, wrapped).failure)
        }
    }

    private fun fixture(prepare: (Context) -> Unit = {}, expectColdDebt: Boolean = false, body: (Fixture) -> Unit) {
        val f = Fixture(prepare)
        var primary: Throwable? = null
        try { f.awaitInventory(); body(f) } catch (failure: Throwable) { primary = failure; throw failure }
        finally {
            try {
                val closure = f.wait(f.owner.settleAll(5_000))
                assertEquals(!expectColdDebt, closure.settled)
                assertTrue(closure.snapshot.captureTasksCompleted && closure.snapshot.operations.all { it.controllerTasksCompleted && it.canDismiss })
                check(f.owned.deleteRecursively())
            }
            catch (cleanup: Throwable) { if (primary != null) primary.addSuppressed(cleanup) else throw cleanup }
        }
    }
    private class Fixture(prepare: (Context) -> Unit,
        prepareInitial: (Context, SafCopyInitialInventory) -> Unit = { _, _ -> }) : SafCopyProcessEnvironment {
        private val app: Application = RuntimeEnvironment.getApplication()
        val owned = File(app.cacheDir, "copy-process-${UUID.randomUUID()}").also { check(it.mkdir()) }
        override val context: Context = object : ContextWrapper(app) {
            override fun getApplicationContext(): Context = this
            override fun getNoBackupFilesDir() = File(owned, "private").also { it.mkdirs() }
        }
        init { prepare(context) }
        override val initialInventory = SafCopyInitialInventory(context)
        init { prepareInitial(context, initialInventory) }
        val promotions = AtomicInteger()
        val demotions = AtomicInteger()
        @Volatile var accountCurrent = true
        @Volatile var failBrowseOpen = false
        @Volatile var catalogJournal: SafRequesterJournal? = null
        var nextClosure = FolderRequesterClosure(true, true, true, false, true)
        val ports = java.util.concurrent.ConcurrentHashMap<String, Port>()
        val target = FolderRequesterTarget("e".repeat(64), "f".repeat(64),
            SafExportResource(SHARED_FOLDERS_APP, "resource", "1".repeat(64)), "export", 1)
        val owner = SafCopyProcessOwner(this)
        private var session = newSession()
        private fun newSession() = TransferForegroundSession({ promotions.incrementAndGet(); Unit }, { demotions.incrementAndGet(); Unit }) { actual, _ -> owner.foregroundLost(actual) }
        init { owner.foregroundStarted(session) }
        fun endForeground() { session.end("Owned fixture service ended") }
        fun startForeground(): TransferForegroundSession = newSession().also { session = it; owner.foregroundStarted(it) }
        fun identity() = SafExportOwner("a".repeat(64), 7, "b".repeat(64), SHARED_FOLDERS_APP, "c".repeat(64), UUID.randomUUID().toString().replace("-", ""))
        override fun accountCurrent(owner: SafExportOwner) = accountCurrent
        override fun captureOwner(expectedAccount: String, accountGeneration: Long) = identity()
        override fun openCatalog(owner: SafExportOwner, retain: (SafCopyOriginalRequester) -> Unit): SafCopyOriginalRequester {
            val journal = catalogJournal
            return Port(owner, target, true, journal).also { ports[owner.nonce] = it; retain(it); journal?.initialize() }
        }
        override fun open(owner: SafExportOwner, target: FolderRequesterTarget, deadlineNanos: Long,
            retain: (SafCopyOriginalRequester) -> Unit): SafCopyOriginalRequester {
            val port = Port(owner, target, false).also { it.closure = nextClosure; ports[owner.nonce] = it; retain(it) }
            check(!failBrowseOpen) { "Scripted original open failure" }
            return port
        }
        fun catalog() = wait(owner.openCatalog(identity(), { accountCurrent }, 5_000))
        fun browseOwner() = wait(owner.openOriginal(identity(), target, { accountCurrent }, 5_000))
        fun awaitInventory() {
            val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
            while (owner.snapshot().coldInventory.status == SafCopyColdStatus.Pending && System.nanoTime() < deadline) {
                shadowOf(Looper.getMainLooper()).idle(); Thread.sleep(1)
            }
            assertNotEquals(SafCopyColdStatus.Pending, owner.snapshot().coldInventory.status)
        }
        fun awaitCondition(condition: () -> Boolean) {
            val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(3)
            while (!condition() && System.nanoTime() < deadline) { shadowOf(Looper.getMainLooper()).idle(); Thread.sleep(1) }
            assertTrue("Owned lifecycle condition did not settle", condition())
        }
        fun <T> wait(future: CompletableFuture<T>): T {
            val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
            while (!future.isDone && System.nanoTime() < deadline) { shadowOf(Looper.getMainLooper()).idle(); Thread.sleep(1) }
            assertTrue("Retained original operation did not complete", future.isDone)
            return future.get(1, TimeUnit.SECONDS)
        }
    }
    private class Port(private val owner: SafExportOwner, private val target: FolderRequesterTarget, private val catalog: Boolean,
        private val journal: SafRequesterJournal? = null) : SafCopyOriginalRequester {
        val opens = 1
        val closes = AtomicInteger()
        val stops = AtomicInteger()
        val copyOpen = AtomicInteger()
        val catalogReads = AtomicInteger()
        val acks = mutableListOf<Long>()
        val requests = mutableListOf<JSONObject>()
        @Volatile var closure = FolderRequesterClosure(true, true, true, false, true)
        @Volatile var holdClose: CountDownLatch? = null
        val closeEntered = CountDownLatch(1)
        override fun context() = FolderRequesterContext(owner, target.peerAccount, target.peerDevice, target.resource, "original-session", target.exportId, target.exportRevision)
        override fun catalogEntries(deadlineNanos: Long): FolderCatalogSnapshot {
            catalogReads.incrementAndGet()
            check(catalog)
            return FolderCatalogSnapshot(owner, "2".repeat(32), "registration", listOf(FolderCatalogRow(target, "Shared folder")))
        }
        override fun originalAdmissionOpen() = stops.get() == 0
        override fun request(operation: JSONObject, signal: CancellationSignal, deadlineNanos: Long): FolderRequesterReply {
            requests += JSONObject(operation.toString())
            return FolderRequesterReply(1, listOf(JSONObject().put("kind", "entries").put("entries", JSONArray()
                .put(JSONObject().put("handle", "original-item").put("directory", false))).put("next_cursor", JSONObject.NULL)))
        }
        override fun acknowledge(requestId: Long) { acks += requestId }
        override fun stopAdmission() { stops.incrementAndGet() }
        override fun closeAndSettle(deadlineNanos: Long): FolderRequesterClosure {
            closes.incrementAndGet(); closeEntered.countDown()
            check(holdClose?.await(5, TimeUnit.SECONDS) != false) { "Owned close gate was not released" }
            journal?.let {
                it.closeWithoutNativeEffect()
                return FolderRequesterClosure(true, false, false, false, it.noEffectClosureRecorded(), true)
            }
            return closure
        }
        override fun copyCleanup(): NativeSafCopyCleanup? = null
        override fun retirementProof(closure: FolderRequesterClosure): NativeSafCopySource.RetirementProof = error("No worker entered")
        override fun copySource(binding: SafCopyBinding): SafCopySource = object : SafCopySource {
            override val binding = binding
            override fun open(signal: CancellationSignal, deadlineNanos: Long): SafCopyReply<SafCopyOpened> { copyOpen.incrementAndGet(); error("No cancelled picker may open source") }
            override fun read(token: String, offset: Long, length: Int, signal: CancellationSignal, deadlineNanos: Long): SafCopyReply<SafCopyRange> = error("No read")
            override fun finish(token: String, signal: CancellationSignal, deadlineNanos: Long): SafCopyReply<SafCopyComplete> = error("No finish")
            override fun acknowledge(requestId: Long) = error("No copy acknowledgment")
            override fun closeCopy(token: String, deadlineNanos: Long): Boolean = error("No copy token")
            override fun cancel() = stopAdmission()
        }
    }
}

class CopyStartupJournalPause(val directory: String) {
    val descriptor = AtomicReference<FileDescriptor?>(null)
    val claimed = AtomicBoolean(false)
    val entered = CountDownLatch(1)
    val release = CountDownLatch(1)
}

@Implements(className = "libcore.io.Linux", minSdk = 26, isInAndroidSdk = false)
class CopyStartupJournalDirectoryShadow : DirectoryChannelShadowLinux() {
    @Implementation
    override fun open(path: String, flags: Int, mode: Int): FileDescriptor {
        val descriptor = super.open(path, flags, mode)
        pause?.takeIf { it.directory == path }?.descriptor?.compareAndSet(null, descriptor)
        return descriptor
    }
    @Implementation
    override fun fstat(descriptor: FileDescriptor): StructStat {
        val result = super.fstat(descriptor)
        val gate = pause
        if (gate != null && gate.descriptor.get() === descriptor && gate.claimed.compareAndSet(false, true)) {
            gate.entered.countDown()
            check(gate.release.await(30, TimeUnit.SECONDS)) { "Owned initialization gate was not released" }
        }
        return result
    }
    companion object { @Volatile var pause: CopyStartupJournalPause? = null }
}
