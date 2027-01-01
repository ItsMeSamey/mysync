package com.smallthingz.centeral.transfer

import android.app.Application
import android.content.Context
import android.content.ContextWrapper
import android.net.Uri
import java.io.Closeable
import java.io.File
import java.nio.file.Files
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CompletableFuture
import java.util.concurrent.CountDownLatch
import java.util.concurrent.ExecutionException
import java.util.concurrent.ScheduledExecutorService
import java.util.concurrent.ScheduledFuture
import java.util.concurrent.ScheduledThreadPoolExecutor
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicReference
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import org.robolectric.annotation.LooperMode

/** Executes the real serial actor; transport only is fake. No JNI or network. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, shadows = [DirectoryChannelShadowLinux::class, DirectoryChannelShadowBlockGuardOs::class])
@LooperMode(LooperMode.Mode.PAUSED)
class FileTransferControllerTest {
    @Test fun startupSavedReclaimCompletesOnceOnRealIdleAndDoesNotRunOnEmptyPolls() {
        lateinit var privateRoot: File
        val scheduler = RecordingScheduler()
        Fixture(automatic = true, startupReclaim = true, scheduler = scheduler,
            prepareContext = { privateRoot = File(transferPrivateRoot(it), "file-transfers-v1") }).use { fixture ->
            await("one-shot maintenance marker") {
                privateRoot.listFiles()?.any { it.name.startsWith("saved-reclaim-v1-") && File(it, "journal.json").isFile } == true
            }
            fixture.awaitActorIdle()
            val checks = fixture.wire.ownerCheckCalls.get()
            assertEquals(2, checks)
            val polls = fixture.wire.pollCalls.get()
            await("ordinary empty waits without maintenance") { fixture.wire.pollCalls.get() >= polls + 3 }
            assertEquals(checks, fixture.wire.ownerCheckCalls.get())
            assertEquals(0, fixture.wire.openCalls.get())
        }
    }

    @Test fun progressContinuesAtQueueTailWhileEmptyAndFailedPollsBackOff() {
        val scheduler = RecordingScheduler()
        Fixture(blockPoll = true, scheduler = scheduler).use { fixture ->
            assertTrue(fixture.wire.pollEntered.await(10, TimeUnit.SECONDS))
            fixture.wire.incoming("scheduled-incoming")
            val command = fixture.controller.connectedRecipients()
            fixture.wire.releasePoll.countDown()
            command.get(10, TimeUnit.SECONDS)
            await("idle poll backoff") { scheduler.delays.size >= 3 }
            assertEquals(listOf(0L, 0L, 100L), scheduler.delays.take(3))
            assertEquals("Queued command precedes the immediate next poll", listOf(1), fixture.wire.recipientPollCounts)
            fixture.wire.failNextPoll.set(true)
            await("failed poll") { fixture.controller.snapshot().error == "Owned test poll failed" }
            await("failure backoff queued") { scheduler.delays.size > fixture.wire.failedPollNumber.get() }
            assertEquals(100L, scheduler.delays[fixture.wire.failedPollNumber.get()])
            assertEquals(1, scheduler.maximumPending.get())
        }
    }

    @Test fun successfulEmptyPollsKeepSnapshotIdentityAndDoNotRepublish() {
        val scheduler = RecordingScheduler()
        Fixture(blockPoll = true, scheduler = scheduler).use { fixture ->
            assertTrue(fixture.wire.pollEntered.await(10, TimeUnit.SECONDS))
            val delivered = mutableListOf<TransferSnapshot>()
            val main = org.robolectric.Shadows.shadowOf(android.os.Looper.getMainLooper())
            val observer = fixture.controller.subscribe { delivered += it }
            try {
                main.idle()
                delivered.clear()
                val initial = fixture.controller.snapshot()
                fixture.wire.releasePoll.countDown()
                // Scheduling the successor proves the preceding actual actor
                // poll returned. No command/barrier that could publish a snapshot.
                await("three completed empty polls") { scheduler.delays.size >= 4 }
                main.idle()
                assertEquals(listOf(0L, 100L, 100L, 100L), scheduler.delays.take(4))
                assertSame("An empty successful wait must not allocate a new snapshot", initial, fixture.controller.snapshot())
                assertTrue("An empty successful wait must not wake observers", delivered.isEmpty())

                fixture.wire.incoming("empty-poll-real-event")
                await("new incoming event") {
                    fixture.controller.snapshot().entries.singleOrNull()?.id == "empty-poll-real-event"
                }
                fixture.awaitActorIdle()
                main.idle()
                val eventSnapshot = fixture.controller.snapshot()
                assertNotSame(initial, eventSnapshot)
                assertTrue(delivered.any { it.entries.singleOrNull()?.id == "empty-poll-real-event" })
                assertEquals(TransferPhase.AwaitingDestination, eventSnapshot.entries.single().phase)
                delivered.clear()
                val afterEvent = scheduler.delays.size
                await("empty waits after event") { scheduler.delays.size >= afterEvent + 3 }
                main.idle()
                assertSame(eventSnapshot, fixture.controller.snapshot())
                assertTrue(delivered.isEmpty())

                fixture.wire.failNextPoll.set(true)
                await("actual failed wait") { fixture.controller.snapshot().error == "Owned test poll failed" }
                fixture.awaitActorIdle()
                main.idle()
                val failed = fixture.controller.snapshot()
                assertNotSame(eventSnapshot, failed)
                assertTrue(delivered.any { it.error == "Owned test poll failed" })
                delivered.clear()
                val afterFailure = scheduler.delays.size
                await("empty waits after failure") { scheduler.delays.size >= afterFailure + 3 }
                main.idle()
                assertSame(failed, fixture.controller.snapshot())
                assertTrue(delivered.isEmpty())

                // Explicit commands and original retirement still publish even
                // without a new provider event; no change to the real worker join.
                fixture.controller.connectedRecipients().get(10, TimeUnit.SECONDS)
                main.idle()
                assertNotSame(failed, fixture.controller.snapshot())
                assertTrue(delivered.isNotEmpty())
                fixture.controller.retire().get(10, TimeUnit.SECONDS)
                main.idle()
                assertTrue(delivered.last().retiring)
                assertEquals(listOf("empty-poll-real-event"), fixture.wire.closed)
                assertWorkerStopped(fixture.wire)
            } finally { observer.close() }
        }
    }

    @Test fun retirementInvalidatesQueuedImmediatePollAndJoinsBeforeReplacement() {
        val scheduler = RecordingScheduler(holdSecondPoll = true)
        Fixture(blockPoll = true, scheduler = scheduler).use { fixture ->
            assertTrue(fixture.wire.pollEntered.await(10, TimeUnit.SECONDS))
            fixture.wire.incoming("retiring-incoming")
            fixture.wire.releasePoll.countDown()
            assertTrue(scheduler.continuationEntered.await(10, TimeUnit.SECONDS))
            val retired = fixture.controller.retire()
            assertFalse(retired.isDone)
            scheduler.releaseContinuation.countDown()
            assertTrue(retired.get(10, TimeUnit.SECONDS).errors.isEmpty())
            assertEquals(1, fixture.wire.pollCalls.get())
            assertEquals(listOf(0L, 0L), scheduler.delays)
            assertEquals(listOf("retiring-incoming"), fixture.wire.closed)
            assertWorkerStopped(fixture.wire)
        }
    }

    @Test fun pausedUiCoalescesProgressAndDeliversFinalRetirementWithoutAnotherPoll() {
        Fixture(blockPoll = true).use { fixture ->
            assertTrue(fixture.wire.pollEntered.await(10, TimeUnit.SECONDS))
            val delivered = mutableListOf<TransferSnapshot>()
            val observer = fixture.controller.subscribe { delivered += it }
            org.robolectric.Shadows.shadowOf(android.os.Looper.getMainLooper()).idle()
            delivered.clear()
            fixture.wire.incoming("latest-incoming")
            fixture.wire.releasePoll.countDown()
            repeat(4) { fixture.controller.connectedRecipients().get(10, TimeUnit.SECONDS) }
            fixture.controller.retire().get(10, TimeUnit.SECONDS)
            org.robolectric.Shadows.shadowOf(android.os.Looper.getMainLooper()).idle()
            assertEquals("One pending callback delivers the latest terminal snapshot", 1, delivered.size)
            assertEquals(fixture.controller.snapshot(), delivered.single())
            assertTrue(delivered.single().retiring)
            observer.close()
        }
    }

    @Test fun listenerPublicationDuringDeliveryIsNotLostAndRemovedObserverCannotReachReplacement() {
        Fixture(blockPoll = true).use { previous ->
            assertTrue(previous.wire.pollEntered.await(10, TimeUnit.SECONDS))
            val reenter = AtomicBoolean(false)
            val reentered = AtomicBoolean(false)
            val delivered = mutableListOf<TransferSnapshot>()
            val observer = previous.controller.subscribe { snapshot ->
                delivered += snapshot
                if (reenter.get() && reentered.compareAndSet(false, true)) {
                    previous.controller.connectedRecipients().get(10, TimeUnit.SECONDS)
                    previous.awaitActorIdle()
                }
            }
            org.robolectric.Shadows.shadowOf(android.os.Looper.getMainLooper()).idle()
            delivered.clear()
            reenter.set(true)
            previous.wire.releasePoll.countDown()
            previous.controller.connectedRecipients().get(10, TimeUnit.SECONDS)
            previous.awaitActorIdle()
            org.robolectric.Shadows.shadowOf(android.os.Looper.getMainLooper()).idle()
            assertTrue(reentered.get())
            assertTrue("Publication during delivery queues a successor", delivered.size >= 2)
            previous.controller.retire().get(10, TimeUnit.SECONDS)
            observer.close() // A final publication is still queued on the paused main looper.
            val oldDeliveries = delivered.size
            Fixture(generation = 8).use { replacement ->
                assertTrue(replacement.wire.pollEntered.await(10, TimeUnit.SECONDS))
                val fresh = mutableListOf<TransferSnapshot>()
                val freshObserver = replacement.controller.subscribe { fresh += it }
                org.robolectric.Shadows.shadowOf(android.os.Looper.getMainLooper()).idle()
                assertEquals(oldDeliveries, delivered.size)
                assertTrue(fresh.isNotEmpty())
                assertTrue(fresh.all { it.owner?.accountGeneration == 8L })
                assertEquals(1, previous.factoryCalls.get())
                freshObserver.close()
            }
        }
        Fixture(blockPoll = true).use { fixture ->
            assertTrue(fixture.wire.pollEntered.await(10, TimeUnit.SECONDS))
            val main = android.os.Handler(android.os.Looper.getMainLooper())
            val selected = fixture.wire.owner
            var currentOwner = selected
            val reads = mutableListOf<CompletableFuture<List<TransferRecipient>>>()
            val answers = mutableListOf<List<TransferRecipient>>()
            val errors = mutableListOf<String>()
            val loading = mutableListOf<Boolean>()
            val refresh = TransferRecipientRefresh(
                isCurrent = { currentOwner == selected && fixture.controller.snapshot().let {
                    it.owner == selected && !it.retiring
                } },
                fetch = { observed ->
                    assertTrue(observed())
                    CompletableFuture<List<TransferRecipient>>().also { reads += it }
                },
                post = { action -> main.post { action() } },
                loading = { loading += it },
                result = { rows, failure ->
                    if (failure == null) answers += rows.orEmpty() else errors += failure.message.orEmpty()
                },
            )
            var revision = -1L
            val observer = fixture.controller.subscribe { snapshot ->
                if (snapshot.owner == selected && snapshot.recipientRevision != revision) {
                    revision = snapshot.recipientRevision
                    refresh.refresh()
                }
            }
            fun deliver() = org.robolectric.Shadows.shadowOf(android.os.Looper.getMainLooper()).idle()
            try {
                deliver()
                assertEquals(1, reads.size)
                fixture.wire.routeChanged("connection_changed")
                fixture.wire.releasePoll.countDown()
                await("authenticated route arrival revision") { fixture.controller.snapshot().recipientRevision == 1L }
                // snapshot() is visible before publish() finishes posting to the paused looper.
                // Fence the actor without issuing another command that would publish for it.
                fixture.awaitActorIdle()
                deliver()
                fixture.wire.eventsTogether {
                    routeChanged("connection_changed")
                    routeChanged("device_changed")
                }
                await("coalesced route revision") { fixture.controller.snapshot().recipientRevision == 3L }
                fixture.awaitActorIdle()
                deliver()
                assertEquals("A burst does not start concurrent recipient reads", 1, reads.size)
                val peer = TransferRecipient(PEER, DEVICE)
                reads[0].complete(emptyList())
                deliver()
                assertTrue("Obsolete initial answer must not hide the newly connected peer", answers.isEmpty())
                assertEquals("Exactly one successor reads the latest burst", 2, reads.size)
                reads[1].complete(listOf(peer))
                deliver()
                assertEquals(listOf(listOf(peer)), answers)
                fixture.wire.routeChanged("connection_changed")
                await("route departure revision") { fixture.controller.snapshot().recipientRevision == 4L }
                fixture.awaitActorIdle()
                deliver()
                assertEquals("Route departure starts exactly one fresh recipient read", 3, reads.size)
                reads[2].complete(emptyList())
                deliver()
                assertTrue("The current list drops the departed route", answers.last().isEmpty())
                refresh.refresh()
                reads[3].completeExceptionally(IllegalStateException("Recipient read failed"))
                deliver()
                assertEquals(listOf("Recipient read failed"), errors)
                assertEquals("Failure alone does not retry", 4, reads.size)
                refresh.refresh()
                refresh.refresh()
                reads[4].completeExceptionally(IllegalStateException("Obsolete failure"))
                deliver()
                assertEquals(6, reads.size)
                assertEquals("Stale error must not overwrite the current view", listOf("Recipient read failed"), errors)
                reads[5].complete(listOf(peer))
                deliver()
                assertEquals(listOf("Recipient read failed"), errors)
                val delivered = answers.size
                refresh.refresh()
                currentOwner = selected.copy(providerGeneration = "replacement-provider")
                reads[6].complete(emptyList())
                deliver()
                refresh.refresh()
                assertEquals("Same account with a new Provider rejects old replies and new old-owner queries", 7, reads.size)
                assertEquals(delivered, answers.size)
                refresh.close()
                currentOwner = selected
                refresh.refresh()
                assertEquals(7, reads.size)
                assertEquals(0, fixture.wire.openCalls.get())
                assertTrue(fixture.readSelections().isEmpty())
            } finally {
                refresh.close()
                observer.close()
            }
        }
        Fixture(blockPoll = true).use { fixture ->
            assertTrue(fixture.wire.pollEntered.await(10, TimeUnit.SECONDS))
            val observed = AtomicBoolean(true)
            val queued = fixture.controller.connectedRecipients(observed::get)
            observed.set(false) // The UI is disposed before the serial actor reaches this read.
            fixture.wire.releasePoll.countDown()
            assertTrue(queued.get(10, TimeUnit.SECONDS).isEmpty())
            assertTrue("Disposed queued read must not call the Provider", fixture.wire.recipientPollCounts.isEmpty())
        }
    }

    @Test fun automaticForegroundFailureCoalescesThenAcceptsOnlyOriginal() = exerciseAutomaticForeground(false)

    @Test fun automaticForegroundRetryNeverAdvancesRetiredOwner() = exerciseAutomaticForeground(true)

    private fun exerciseAutomaticForeground(retireBeforeRetry: Boolean) {
        org.robolectric.shadows.ShadowEnvironment.setExternalStorageState(android.os.Environment.MEDIA_MOUNTED)
        val main = org.robolectric.Shadows.shadowOf(android.os.Looper.getMainLooper())
        Fixture(automatic = true).use { f ->
            val offer = TransferOffer("44".repeat(16), "report.txt", 0, transferSha256(ByteArray(0)))
            f.wire.incoming("original", peerOverride = TransferPeer("original", ACCOUNT, DEVICE, false), offer = offer)
            await("original pending") { f.controller.snapshot().entries.singleOrNull()?.phase == TransferPhase.AwaitingDestination }
            // Use the real private coordinator/slot/foreground lease. Only the native
            // transport is fake; no production test hook or singleton replacement.
            val type = FileTransferRuntime::class.java
            val runtime = type.getDeclaredConstructor(Context::class.java).apply { isAccessible = true }
                .newInstance(RuntimeEnvironment.getApplication())
            val worker = type.getDeclaredField("coordinator").apply { isAccessible = true }
                .get(runtime) as java.util.concurrent.ExecutorService
            val promotions = AtomicInteger()
            val foreground = TransferForegroundSession({
                if (promotions.incrementAndGet() == 1) error("First foreground promotion failed before admission")
            }, {}, { original, _ -> runtime.foregroundLost(original) })
            val slotType = type.declaredClasses.single { it.simpleName == "Slot" }
            val slot = slotType.getDeclaredConstructor(FileTransferController::class.java, TransferOwner::class.java,
                TransferForegroundSession::class.java).apply { isAccessible = true }.newInstance(f.controller, f.wire.owner, foreground)
            val slotField = type.getDeclaredField("slot").apply { isAccessible = true }
            val maybe = type.getDeclaredMethod("maybeAutomaticReceive", slotType).apply { isAccessible = true }
            val retry = slotType.getDeclaredField("automaticRetryScheduled").apply { isAccessible = true }
            fun barrier() { worker.submit {}.get(10, TimeUnit.SECONDS) }
            fun observe(times: Int = 1) { worker.submit { repeat(times) { maybe.invoke(runtime, slot) } }.get(10, TimeUnit.SECONDS) }
            fun pumpUntil(label: String, condition: () -> Boolean) {
                val end = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
                while (true) { barrier(); main.idle(); barrier(); if (condition()) return
                    check(System.nanoTime() < end) { "Timed out at $label" }; Thread.sleep(1) }
            }
            runtime.foregroundStarted(foreground)
            worker.submit { slotField.set(runtime, slot) }.get(10, TimeUnit.SECONDS)
            try {
                observe(20)
                pumpUntil("known preadmission failure") { worker.submit<Boolean> { retry.getBoolean(slot) }.get(10, TimeUnit.SECONDS) }
                assertEquals(1, promotions.get()); assertTrue(f.wire.accepted.isEmpty()); assertTrue(f.wire.rejected.isEmpty())
                observe(20); main.idle(); barrier()
                assertEquals("Repeated observations must coalesce", 1, promotions.get())
                if (retireBeforeRetry) {
                    val stopping = runtime.retire()
                    pumpUntil("original retire") { stopping.isDone }
                    assertTrue(stopping.get().safeForAccountShutdown)
                    main.idleFor(1, TimeUnit.SECONDS); barrier()
                    assertEquals(1, promotions.get()); assertTrue(f.wire.accepted.isEmpty())
                    assertEquals(listOf("original"), f.wire.closed)
                } else {
                    main.idleFor(250, TimeUnit.MILLISECONDS)
                    pumpUntil("one exact accepted original") { f.wire.accepted.size == 1 }
                    f.awaitActorIdle()
                    observe(20); main.idle(); barrier()
                    assertEquals(2, promotions.get()); assertEquals(listOf("original"), f.wire.accepted)
                    assertEquals(listOf("original" to TransferFrame.Checkpoint(0)), f.wire.written)
                }
            } finally {
                val stopping = runtime.retire()
                pumpUntil("real actor and foreground lease join") { stopping.isDone }
                assertTrue(stopping.get().safeForAccountShutdown)
                // Drain the original delayed callback, if any, while its executor is live.
                main.idleFor(1, TimeUnit.SECONDS); barrier()
                worker.shutdown(); assertTrue(worker.awaitTermination(10, TimeUnit.SECONDS))
            }
        }
    }

    @Test fun automaticSameAccountAdmissionNeedsNoActivityOrDestinationAndNeverAcceptsTwice() {
        org.robolectric.shadows.ShadowEnvironment.setExternalStorageState(android.os.Environment.MEDIA_MOUNTED)
        Fixture(automatic = true).use { f ->
            val offer = TransferOffer("44".repeat(16), "report.txt", 0, transferSha256(ByteArray(0)))
            val sender = TransferRecipient(ACCOUNT, DEVICE)
            f.wire.incoming("auto-original", peerOverride = TransferPeer("auto-original", ACCOUNT, DEVICE, false), offer = offer)
            await("automatic pending") { f.controller.snapshot().entries.singleOrNull()?.phase == TransferPhase.AwaitingDestination }
            assertTrue(f.controller.acceptAutomatic(f.wire.owner, "auto-original", offer, sender).get(10, TimeUnit.SECONDS))
            assertEquals(listOf("auto-original"), f.wire.accepted)
            assertEquals(listOf("auto-original" to TransferFrame.Checkpoint(0)), f.wire.written)
            assertNull(f.controller.snapshot().entries.single().destinationUri)
            assertThrows(ExecutionException::class.java) {
                f.controller.acceptAutomatic(f.wire.owner, "auto-original", offer, sender).get(10, TimeUnit.SECONDS)
            }
            assertEquals(listOf("auto-original"), f.wire.accepted)
        }
    }

    @Test fun realStartupActorRecoversOriginalLocalReservationOnceWithoutNetworkEffects() {
        org.robolectric.shadows.ShadowEnvironment.setExternalStorageState(android.os.Environment.MEDIA_MOUNTED)
        val bytes = "startup original actor".toByteArray()
        val b = TransferBinding("com.smallthingz.centeral.files.qa", ACCOUNT, ACCOUNT, DEVICE,
            TransferOffer("12".repeat(16), "received.txt", bytes.size.toLong(), transferSha256(bytes)))
        lateinit var media: TransferSafStorageTest.AutomaticMedia
        Fixture(automatic = true, prepareContext = { context ->
            media = TransferSafStorageTest.AutomaticMedia(File(context.noBackupFilesDir, "startup-media"),
                context.packageName).apply {
                failAfterInsert = true
                attachInfo(context, android.content.pm.ProviderInfo().apply { authority = "media" })
            }
            org.robolectric.shadows.ShadowContentResolver.registerProviderInternal("media", media)
            SafTransferStorage(context).receive(b).use { stage ->
                stage.prepareAutomatic(TransferOwner(ACCOUNT, 6, "66".repeat(32)), "original", "44".repeat(32)) { false }
                stage.append(0, bytes)
                assertThrows(IllegalStateException::class.java) { stage.finish() }
            }
            assertFalse(media.file.exists())
        }).use { f ->
            try {
                f.awaitActorIdle()
                assertEquals(1, f.wire.recoveryCalls.get())
                assertArrayEquals(bytes, media.file.readBytes())
                assertEquals(1, media.inserts); assertEquals(1, media.writes); assertEquals(1, media.updates)
                assertFalse(media.pending)
                assertTrue(f.wire.accepted.isEmpty()); assertTrue(f.wire.written.isEmpty())
                assertTrue(f.wire.rejected.isEmpty()); assertTrue(f.wire.closed.isEmpty())
                assertEquals(0, f.wire.openCalls.get())
                f.awaitActorIdle()
                assertEquals(1, f.wire.recoveryCalls.get())
            } finally { media.closeDescriptors() }
        }
    }

    @Test fun automaticForeignAccountNeverAccepts() {
        Fixture(automatic = true).use { f ->
            f.wire.incoming("foreign")
            await("foreign refusal") { "foreign" in f.wire.rejected || "foreign" in f.wire.closed }
            assertTrue(f.wire.accepted.isEmpty())
            assertTrue(f.wire.written.isEmpty())
        }
    }

    @Test fun automaticRevokedOrChangedOwnerNeverAccepts() {
        org.robolectric.shadows.ShadowEnvironment.setExternalStorageState(android.os.Environment.MEDIA_MOUNTED)
        Fixture(automatic = true).use { f ->
            val offer = TransferOffer("44".repeat(16), "report.txt", 0, transferSha256(ByteArray(0)))
            val sender = TransferRecipient(ACCOUNT, DEVICE)
            f.wire.incoming("revoked", peerOverride = TransferPeer("revoked", ACCOUNT, DEVICE, false), offer = offer)
            await("pending exact owner") { f.controller.snapshot().entries.singleOrNull()?.phase == TransferPhase.AwaitingDestination }
            assertThrows(ExecutionException::class.java) {
                f.controller.acceptAutomatic(f.wire.owner.copy(accountGeneration = 99), "revoked", offer, sender).get(10, TimeUnit.SECONDS)
            }
            f.wire.automaticAllowed = false
            assertThrows(ExecutionException::class.java) {
                f.controller.acceptAutomatic(f.wire.owner, "revoked", offer, sender).get(10, TimeUnit.SECONDS)
            }
            assertTrue(f.wire.accepted.isEmpty())
            assertTrue(f.wire.written.isEmpty())
        }
    }

    @Test fun incomingOfferRequiresUserDestinationAndRetirementClosesItsOwnedSessionOnce() {
        for (failClose in listOf(false, true)) {
            Fixture().use { fixture ->
                fixture.wire.incoming("incoming-1")
                await("incoming offer") { fixture.controller.snapshot().entries.singleOrNull()?.phase == TransferPhase.AwaitingDestination }
                assertTrue(fixture.wire.accepted.isEmpty())
                assertTrue(fixture.wire.written.isEmpty())
                assertNull(fixture.controller.snapshot().entries.single().destinationUri)
                val picker = fixture.controller.chooseDestination("incoming-1").get(10, TimeUnit.SECONDS)
                assertFalse(picker.existingDestination)
                assertTrue(picker.token.isNotBlank())
                fixture.wire.failCloseAfterAttempt = failClose
                val retired = fixture.controller.retire().get(10, TimeUnit.SECONDS)
                assertEquals(failClose, retired.errors.any { it.startsWith("Session cleanup:") })
                if (!failClose) assertTrue(retired.errors.isEmpty())
                assertThrows(ExecutionException::class.java) {
                    fixture.controller.destinationResult(picker.token, Uri.parse("content://owned-test/late-destination"), 3)
                        .get(10, TimeUnit.SECONDS)
                }
                assertEquals(listOf("incoming-1"), fixture.wire.closed)
                assertTrue(fixture.wire.accepted.isEmpty())
                assertWorkerStopped(fixture.wire)
                assertSame(retired, fixture.controller.retire().get(10, TimeUnit.SECONDS))
                assertEquals(listOf("incoming-1"), fixture.wire.closed)
                assertEquals(1, fixture.factoryCalls.get())
            }
        }
    }

    @Test fun retirementWaitsForRealActorExitAndRejectsAlreadyQueuedSendBeforeMutation() {
        Fixture(blockPoll = true).use { fixture ->
            assertTrue(fixture.wire.pollEntered.await(10, TimeUnit.SECONDS))
            val queued = fixture.controller.send(Uri.parse("content://owned-test/source"), 1,
                TransferRecipient(PEER, DEVICE))
            val retired = fixture.controller.retire()
            assertFalse("Blocked actor has not physically joined", retired.isDone)
            assertFalse("Queued send cannot run through the blocked actor", queued.isDone)
            fixture.wire.releasePoll.countDown()
            assertThrows(ExecutionException::class.java) { queued.get(10, TimeUnit.SECONDS) }
            assertTrue(retired.get(10, TimeUnit.SECONDS).errors.isEmpty())
            assertEquals(0, fixture.wire.openCalls.get())
            assertTrue(fixture.controller.snapshot().entries.isEmpty())
            assertWorkerStopped(fixture.wire)
            assertSame("Retirement is idempotent, never a second cleanup dispatch", retired, fixture.controller.retire())
        }
    }

    @Test fun ambiguousCloseReportsFailureButStillJoinsAndDoesNotReplayClose() {
        Fixture().use { fixture ->
            fixture.wire.incoming("incoming-close-unknown")
            await("pending receive") { fixture.controller.snapshot().entries.size == 1 }
            fixture.wire.failCloseAfterAttempt = true
            val result = fixture.controller.retire().get(10, TimeUnit.SECONDS)
            assertFalse("Unknown close must not become a successful retirement", result.errors.isEmpty())
            assertEquals(listOf("incoming-close-unknown"), fixture.wire.closed)
            assertWorkerStopped(fixture.wire)
            fixture.controller.retire().get(10, TimeUnit.SECONDS)
            assertEquals("A completed retirement handle must not replay unknown close", 1, fixture.wire.closed.size)
        }
    }

    @Test fun malformedOwnedOfferDoesNotEscapeRetirementSessionCleanup() {
        Fixture().use { fixture ->
            fixture.wire.incoming("incoming-invalid-offer", validOffer = false)
            await("invalid offer observed") { fixture.controller.snapshot().error != null ||
                fixture.controller.snapshot().entries.any { it.error != null } }
            fixture.controller.retire().get(10, TimeUnit.SECONDS)
            val terminalCalls = fixture.wire.closed + fixture.wire.rejected
            assertEquals("Owned matching-protocol session must be rejected/closed once even when offer parsing fails",
                listOf("incoming-invalid-offer"), terminalCalls)
            assertTrue(fixture.wire.accepted.isEmpty())
            assertWorkerStopped(fixture.wire)
        }
    }

    @Test fun incomingAdmissionRejectsDifferentSessionOrLocallyInitiatedPeer() {
        for (peer in listOf(
            TransferPeer("different-session", PEER, DEVICE, false),
            TransferPeer("incoming-peer-check", PEER, DEVICE, true),
        )) {
            Fixture().use { fixture ->
                fixture.wire.incoming("incoming-peer-check", peerOverride = peer)
                await("authenticated route mismatch") { fixture.controller.snapshot().error != null ||
                    fixture.controller.snapshot().entries.any { it.error != null } }
                assertTrue(fixture.wire.accepted.isEmpty())
                assertTrue(fixture.controller.snapshot().entries.none { it.phase == TransferPhase.AwaitingDestination })
                fixture.controller.retire().get(10, TimeUnit.SECONDS)
                assertEquals(listOf("incoming-peer-check"), fixture.wire.closed + fixture.wire.rejected)
                assertWorkerStopped(fixture.wire)
            }
        }
    }

    @Test fun throwingDocumentCancellationStillClosesSessionsAndJoinsActualActor() {
        val cancellationCalls = AtomicInteger()
        Fixture(cancelDocumentIo = {
            cancellationCalls.incrementAndGet()
            error("Owned document cancellation failed")
        }).use { fixture ->
            fixture.wire.incoming("incoming-cancellation-failure")
            await("incoming offer") { fixture.controller.snapshot().entries.size == 1 }
            val retirement = fixture.controller.retire()
            val result = retirement.get(10, TimeUnit.SECONDS)
            assertTrue(result.errors.any { it.contains("Document operation cancellation") })
            assertEquals(listOf("incoming-cancellation-failure"), fixture.wire.closed)
            assertWorkerStopped(fixture.wire)
            assertSame(retirement, fixture.controller.retire())
            assertEquals(1, cancellationCalls.get())
        }
    }

    @Test fun blockedDocumentCancellationDoesNotBlockCallerOrPrematurelyCompleteRetirement() {
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
        val cancellationCalls = AtomicInteger()
        Fixture(cancelDocumentIo = {
            cancellationCalls.incrementAndGet()
            entered.countDown()
            check(release.await(10, TimeUnit.SECONDS)) { "Owned cancellation was not released" }
        }).use { fixture ->
            try {
                fixture.wire.incoming("incoming-cancellation-pending")
                await("incoming offer") { fixture.controller.snapshot().entries.size == 1 }
                val retirement = fixture.controller.retire()
                assertTrue(entered.await(10, TimeUnit.SECONDS))
                await("actor-owned session closure") { fixture.wire.closed.size == 1 }
                assertFalse("A pending document close is part of retirement", retirement.isDone)
                assertSame(retirement, fixture.controller.retire())
                release.countDown()
                assertTrue(retirement.get(10, TimeUnit.SECONDS).errors.isEmpty())
                assertWorkerStopped(fixture.wire)
                assertEquals(1, cancellationCalls.get())
            } finally { release.countDown() }
        }
    }

    @Test fun cancelCannotEraseAnUnresolvedOpenWhenNoSessionIdentityWasReturned() {
        for (generation in listOf("fixed-provider-generation", "retired-provider-generation")) {
            val id = "55".repeat(16)
            val saved = JSONObject().put("id", id).put("local_account", ACCOUNT)
                .put("peer_account", PEER).put("peer_device", DEVICE)
                .put("source_uri", "content://owned-test/source").put("flags", 1)
                .put("state", "opening").put("provider_generation", generation)
                .put("offer", TransferOffer(id, "report.txt", 0, transferSha256(ByteArray(0))).toJson())
            Fixture(initialSelections = listOf(saved)).use { fixture ->
                await("unresolved prior admission") {
                    fixture.controller.snapshot().entries.singleOrNull()?.phase == TransferPhase.OutcomeUnknown
                }
                assertThrows(ExecutionException::class.java) { fixture.controller.cancel(id).get(10, TimeUnit.SECONDS) }
                assertEquals(TransferPhase.OutcomeUnknown, fixture.controller.snapshot().entries.single().phase)
                assertEquals("opening", fixture.readSelections().single().getString("state"))
                assertEquals(0, fixture.wire.openCalls.get())
                assertTrue(fixture.wire.closed.isEmpty())
            }
        }
    }

    @Test fun completedOutgoingRestoresAcknowledgedBytesWithoutInventingIncompleteProgress() {
        val bytes = "verified outgoing bytes".toByteArray()
        val records = listOf("completed", "interrupted", "cancelled").mapIndexed { index, state ->
            val id = (index + 1).toString().repeat(32)
            JSONObject().put("id", id).put("local_account", ACCOUNT)
                .put("peer_account", PEER).put("peer_device", DEVICE)
                .put("source_uri", "content://owned-test/source").put("flags", 1).put("state", state)
                .put("offer", TransferOffer(id, "report.txt", bytes.size.toLong(), transferSha256(bytes)).toJson())
        }
        Fixture(initialSelections = records).use { fixture ->
            await("restored outgoing history") { fixture.controller.snapshot().entries.size == 3 }
            val rows = fixture.controller.snapshot().entries
            val completed = rows.single { it.phase == TransferPhase.Completed }
            assertEquals(bytes.size.toLong(), completed.transferredBytes)
            assertTrue(completed.restoredVerifiedOutgoing)
            rows.filter { it.phase != TransferPhase.Completed }.forEach {
                assertEquals(0L, it.transferredBytes)
                assertFalse(it.restoredVerifiedOutgoing)
            }
            assertEquals(records.map { it.toString() }, fixture.readSelections().map { it.toString() })
            assertEquals(0, fixture.wire.openCalls.get())
            assertTrue(fixture.wire.accepted.isEmpty())
            assertTrue(fixture.wire.written.isEmpty())
        }
    }

    @Test fun replayedClosedReceiveRestoresOnlyVerifiedReceiptAndPreservesReplayErrors() {
        val bytes = "verified incoming bytes".toByteArray()
        val offer = TransferOffer("66".repeat(16), "received.txt", bytes.size.toLong(), transferSha256(bytes))
        val replayPayloads = listOf(null, TransferFrame.Finish.encode(),
            TransferFrame.Finish.encode().copyOf(2), ByteArray(8))
        for (payload in replayPayloads) {
            lateinit var journal: File
            lateinit var journalBefore: ByteArray
            lateinit var document: File
            lateinit var uri: Uri
            Fixture(prepareContext = { context ->
                val provider = receiptProvider(context)
                uri = provider.document("receipt", "received.txt", ByteArray(0))
                val binding = TransferBinding("com.smallthingz.centeral.files.qa", ACCOUNT, PEER, DEVICE, offer)
                val storage = SafTransferStorage(context)
                try {
                    storage.receive(binding).use { stage ->
                        stage.chooseNewDestination(uri, DOCUMENT_FLAGS)
                        stage.append(0, bytes)
                        stage.finish()
                    }
                } finally { provider.closePipes() }
                assertTrue(storage.hasCommittedReceipt(binding))
                journal = File(context.noBackupFilesDir, "file-transfers-v1/in-${binding.storageKey()}/journal.json")
                journalBefore = journal.readBytes()
                document = provider.file(uri)
                document.writeText("User edited after the verified save")
                provider.beforeReadOpen = { error("Restoring historical receipt must not read the document") }
            }).use { fixture ->
                fixture.wire.incoming("restored-receive", offer = offer)
                if (payload != null) fixture.wire.data("restored-receive", payload)
                fixture.wire.closedEvent("restored-receive")
                await("durable receive receipt") {
                    fixture.controller.snapshot().entries.singleOrNull()?.phase == TransferPhase.SavedToProvider
                }
                val row = fixture.controller.snapshot().entries.single()
                assertEquals(offer.size, row.transferredBytes)
                assertEquals(uri.toString(), row.destinationUri)
                assertTrue(row.historicalReceipt)
                assertFalse(row.sessionCleanupPending)
                if (payload == null) assertNull(row.error) else assertNotNull("Replay failure remains visible", row.error)
                assertTrue(fixture.wire.accepted.isEmpty())
                assertTrue(fixture.wire.written.isEmpty())
                assertEquals(0, fixture.wire.openCalls.get())
                assertArrayEquals(journalBefore, journal.readBytes())
                assertEquals("User edited after the verified save", document.readText())
                assertTrue(fixture.controller.retire().get(10, TimeUnit.SECONDS).errors.isEmpty())
                assertWorkerStopped(fixture.wire)
                assertArrayEquals(journalBefore, journal.readBytes())
            }
        }
    }

    @Test fun closedReceiveWithoutExactCommittedReceiptStaysInterrupted() {
        val bytes = "not automatically completed".toByteArray()
        val offer = TransferOffer("77".repeat(16), "received.txt", bytes.size.toLong(), transferSha256(bytes))
        for (receipt in listOf("absent", "commit_pending", "other_peer")) {
            Fixture(prepareContext = { context ->
                if (receipt != "absent") {
                    val provider = receiptProvider(context)
                    val uri = provider.document("unverified", "received.txt", ByteArray(0))
                    val binding = TransferBinding("com.smallthingz.centeral.files.qa", ACCOUNT, PEER,
                        if (receipt == "other_peer") "99".repeat(32) else DEVICE, offer)
                    try {
                        SafTransferStorage(context).receive(binding).use { stage ->
                            stage.chooseNewDestination(uri, DOCUMENT_FLAGS)
                            stage.append(0, bytes)
                            if (receipt == "commit_pending") {
                                provider.failNextReadAfterWrite = true
                                val failure = assertThrows(PendingDocumentCommitException::class.java) { stage.finish() }
                                assertTrue(failure.cause is java.io.FileNotFoundException)
                                assertEquals(uri.toString(), failure.documentUri)
                            } else stage.finish()
                        }
                    } finally { provider.closePipes() }
                    assertEquals(receipt == "other_peer", SafTransferStorage(context).hasCommittedReceipt(binding))
                }
            }).use { fixture ->
                fixture.wire.incoming("incomplete-receive", offer = offer)
                fixture.wire.closedEvent("incomplete-receive")
                await("incomplete receive closure") {
                    fixture.controller.snapshot().entries.singleOrNull()?.phase == TransferPhase.Interrupted
                }
                val row = fixture.controller.snapshot().entries.single()
                assertEquals(0L, row.transferredBytes)
                assertFalse(row.historicalReceipt)
                assertNull(row.destinationUri)
                assertEquals("The session closed before transfer completion.", row.error)
                assertTrue(fixture.wire.accepted.isEmpty())
                assertTrue(fixture.wire.written.isEmpty())
                assertTrue(fixture.wire.closed.isEmpty())
            }
        }
    }

    @Test fun receivePollFlushesLegacySingleChunkAndEveryTailCheckpointWithoutFinish() {
        ReceivingFixture("abcdef".toByteArray()).use { receive ->
            val fixture = receive.fixture
            fixture.wire.data(receive.session, TransferFrame.Chunk(0, "ab".toByteArray()).encode())
            await("legacy sender acknowledgment") { receive.checkpoints() == listOf(0L, 2L) }
            val durableAtAcknowledgment = CopyOnWriteArrayList<Long>()
            fixture.wire.beforeWrite = { _, frame ->
                if (frame is TransferFrame.Checkpoint && frame.nextOffset > 2) {
                    durableAtAcknowledgment += JSONObject(receive.journal.readText()).getLong("next_offset")
                }
            }
            val first = TransferFrame.Chunk(2, "c".toByteArray()).encode()
            fixture.wire.eventsTogether {
                data(receive.session, first.copyOfRange(0, 5))
                data(receive.session, first.copyOfRange(5, first.size) +
                    TransferFrame.Chunk(3, "def".toByteArray()).encode())
            }
            await("tail acknowledgments without another sender frame") {
                receive.checkpoints() == listOf(0L, 2L, 3L, 6L)
            }
            assertEquals(listOf(6L, 6L), durableAtAcknowledgment)
            assertEquals(TransferPhase.Receiving, fixture.controller.snapshot().entries.single().phase)
            assertArrayEquals("abcdef".toByteArray(), receive.stage.readBytes())
            assertEquals(0, receive.documents.writes)
        }
    }

    @Test fun receiveCapFlushesSixteenThenTailAndFinishUsesTheSameDigest() {
        val bytes = ByteArray(17) { it.toByte() }
        ReceivingFixture(bytes).use { receive ->
            val durableAtAcknowledgment = CopyOnWriteArrayList<Long>()
            receive.fixture.wire.beforeWrite = { _, frame ->
                if (frame is TransferFrame.Checkpoint && frame.nextOffset > 0) {
                    durableAtAcknowledgment += JSONObject(receive.journal.readText()).getLong("next_offset")
                }
            }
            receive.fixture.wire.eventsTogether {
                bytes.forEachIndexed { index, value ->
                    data(receive.session, TransferFrame.Chunk(index.toLong(), byteArrayOf(value)).encode())
                }
                data(receive.session, TransferFrame.Finish.encode())
            }
            await("batch finish") {
                receive.fixture.controller.snapshot().entries.single().phase == TransferPhase.SavedToProvider &&
                    receive.fixture.wire.written.lastOrNull()?.second == TransferFrame.Complete
            }
            assertEquals((0L..17L).toList(), receive.checkpoints())
            assertEquals(List(16) { 16L } + 17L, durableAtAcknowledgment)
            assertArrayEquals(bytes, receive.documents.file(receive.destination).readBytes())
            assertEquals(1, receive.documents.writes)
            assertEquals(TransferFrame.Complete, receive.fixture.wire.written.last().second)
        }
    }

    @Test fun receiveFlushesBeforeAnotherSessionAndBeforeClosureIgnoringLaterData() {
        ReceivingFixture("abcdef".toByteArray()).use { receive ->
            val boundary = CopyOnWriteArrayList<Long>()
            receive.fixture.wire.beforePeer = { session ->
                if (session == "other-session") boundary += JSONObject(receive.journal.readText()).getLong("next_offset")
            }
            receive.fixture.wire.eventsTogether {
                data(receive.session, TransferFrame.Chunk(0, "ab".toByteArray()).encode())
                incoming("other-session")
                data(receive.session, TransferFrame.Chunk(2, "c".toByteArray()).encode())
                closedEvent(receive.session)
                data(receive.session, TransferFrame.Chunk(3, "def".toByteArray()).encode())
            }
            await("closed receive") {
                receive.fixture.controller.snapshot().entries.single { it.id == receive.session }.phase == TransferPhase.Interrupted
            }
            assertEquals(listOf(2L), boundary)
            assertEquals(listOf(0L, 2L, 3L), receive.checkpoints())
            SafTransferStorage(receive.context).receive(receive.binding).use { assertEquals(3L, it.nextOffset) }
            assertArrayEquals("abc".toByteArray(), receive.stage.readBytes())
            assertTrue(receive.fixture.wire.written.none { it.first == "other-session" })
        }
    }

    @Test fun compactReceiveFlushesBeforeControlAndLateMalformedPayloadConsumesOnlyItsRow() {
        for (bad in listOf("!===", java.util.Base64.getEncoder().encodeToString(ByteArray(MAX_TRANSFER_FRAME + 1)))) {
            ReceivingFixture("abcd".toByteArray()).use { receive ->
                val wire = receive.fixture.wire
                val first = TransferFrame.Chunk(0, "ab".toByteArray()).encode()
                val durableBeforeControl = CopyOnWriteArrayList<Pair<String, Long>>()
                wire.beforePeer = { session ->
                    if (session == "control-before-bad" || session == "control-after-bad") {
                        durableBeforeControl += session to JSONObject(receive.journal.readText()).getLong("next_offset")
                    }
                }
                wire.eventsTogether {
                    compactData(receive.session, java.util.Base64.getEncoder().encodeToString(first))
                    incoming("control-before-bad", compact = true)
                    compactData(receive.session, bad)
                    compactData(receive.session, "!===") // Closed row must not read or dispatch this payload.
                    incoming("control-after-bad", offer = TransferOffer("55".repeat(16), "later.txt", 0,
                        transferSha256(ByteArray(0))), compact = true)
                }
                await("later control dispatched after compact row failure") {
                    receive.fixture.controller.snapshot().entries.any { it.id == "control-after-bad" }
                }
                assertEquals(listOf("control-before-bad" to 2L, "control-after-bad" to 2L), durableBeforeControl)
                assertEquals(listOf(0L, 2L), receive.checkpoints())
                assertEquals(listOf(receive.session), wire.closed)
                assertArrayEquals("ab".toByteArray(), receive.stage.readBytes())
            }
        }
    }

    @Test fun ownedWaitAcceptsLegacyAndMixedCompactRepliesAndRejectsChangedGeneration() {
        val reliable = JSONObject().put("type", "session_data").put("session_id", "some-session")
        val control = JSONObject().put("type", "device_changed").put("id", "other-device")
        fun wire(kind: String, data: org.json.JSONArray) = JSONObject().put("result", kind)
            .put("data", data).put("provider_generation", "owner-generation")
        val legacy = wire("events", org.json.JSONArray().put(JSONObject().put("sequence", 9)
            .put("event", reliable.put("payload", org.json.JSONArray().put(0).put(255)))))
        val compact = wire("events_compact_v1", org.json.JSONArray()
            .put(JSONObject().put("sequence", 9).put("item", JSONObject().put("session_data",
                JSONObject().put("session_id", "some-session").put("payload", "AP8="))))
            .put(JSONObject().put("sequence", 12).put("item", JSONObject().put("event", control))))
        val old = transferEventRecords(legacy, "owner-generation").single()
        val records = transferEventRecords(compact, "owner-generation")
        assertEquals(listOf(9L, 12L), records.map { it.sequence })
        assertArrayEquals(old.payload(old.event()), records[0].payload(records[0].event()))
        assertEquals("other-device", records[1].event().getString("id"))
        assertThrows(IllegalStateException::class.java) { transferEventRecords(compact, "replacement") }
    }

    @Test fun receiveJournalFailureEmitsNoBatchAcknowledgmentAndReopensOldCheckpoint() {
        ReceivingFixture("abcdef".toByteArray()).use { receive ->
            val blockedJournal = File(receive.journal.parentFile!!, "journal.next").also { check(it.mkdir()) }
            try {
                receive.fixture.wire.eventsTogether {
                    data(receive.session, TransferFrame.Chunk(0, "abc".toByteArray()).encode())
                    data(receive.session, TransferFrame.Chunk(3, "def".toByteArray()).encode())
                }
                await("storage failure before acknowledgment") {
                    receive.fixture.controller.snapshot().entries.single().phase == TransferPhase.Interrupted
                }
                assertEquals(listOf(0L), receive.checkpoints())
                assertEquals(listOf(receive.session), receive.fixture.wire.closed)
                assertArrayEquals("abcdef".toByteArray(), receive.stage.readBytes())
            } finally { assertTrue(blockedJournal.delete()) }
            SafTransferStorage(receive.context).receive(receive.binding).use { stage ->
                assertEquals(0L, stage.nextOffset)
                assertEquals(0L, receive.stage.length())
            }
        }
    }

    @Test fun receiveCancelFlushesItsPrefixAndIgnoresFollowingChunks() {
        ReceivingFixture("abcdef".toByteArray()).use { receive ->
            receive.fixture.wire.eventsTogether {
                data(receive.session, TransferFrame.Chunk(0, "abc".toByteArray()).encode() +
                    TransferFrame.Cancel.encode() + TransferFrame.Chunk(3, "def".toByteArray()).encode())
            }
            await("remote cancellation") {
                receive.fixture.controller.snapshot().entries.single().phase == TransferPhase.Cancelled
            }
            assertEquals(listOf(0L, 3L), receive.checkpoints())
            assertEquals(listOf(receive.session), receive.fixture.wire.closed)
            SafTransferStorage(receive.context).receive(receive.binding).use { assertEquals(3L, it.nextOffset) }
            assertArrayEquals("abc".toByteArray(), receive.stage.readBytes())
            assertEquals(0, receive.documents.writes)
        }
    }

    @Test fun failedAcknowledgmentAndAmbiguousCloseStopLaterFramesButRetainDurableBatch() {
        ReceivingFixture("abcdefgh".toByteArray()).use { receive ->
            val wire = receive.fixture.wire
            wire.failCloseAfterAttempt = true
            wire.beforeWrite = { _, frame ->
                if (frame is TransferFrame.Checkpoint && frame.nextOffset > 0) error("Owned acknowledgment failed")
            }
            wire.eventsTogether {
                data(receive.session, TransferFrame.Chunk(0, "ab".toByteArray()).encode())
                data(receive.session, TransferFrame.Chunk(2, "cd".toByteArray()).encode())
                // The control event forces this batch to flush before subsequent data is dispatched.
                incoming("failure-boundary")
                data(receive.session, TransferFrame.Chunk(4, "efgh".toByteArray()).encode())
                data(receive.session, TransferFrame.Finish.encode())
            }
            await("ambiguous close after acknowledgment error") {
                val row = receive.fixture.controller.snapshot().entries.first { it.id == receive.session }
                row.phase == TransferPhase.Interrupted && row.sessionCleanupPending
            }
            await("later returned events consumed without dispatch") {
                receive.fixture.controller.snapshot().entries.any { it.id == "failure-boundary" }
            }
            receive.fixture.awaitActorIdle()
            assertEquals(listOf(0L), receive.checkpoints())
            assertEquals(listOf(0L, 2L), wire.writeAttempts.mapNotNull {
                (it.second as? TransferFrame.Checkpoint)?.nextOffset
            })
            assertEquals(listOf(receive.session), wire.closed)
            SafTransferStorage(receive.context).receive(receive.binding).use { assertEquals(4L, it.nextOffset) }
            assertArrayEquals("abcd".toByteArray(), receive.stage.readBytes())
            assertEquals(0, receive.documents.writes)
            wire.failCloseAfterAttempt = false // Retirement may reconcile the still-owned session normally.
        }
    }

    @Test fun retirementDuringAcknowledgmentStopsRemainingBatchBeforeReplacementController() {
        ReceivingFixture("abcdef".toByteArray()).use { receive ->
            val entered = CountDownLatch(1)
            val release = CountDownLatch(1)
            receive.fixture.wire.beforeWrite = { _, frame ->
                if (frame is TransferFrame.Checkpoint && frame.nextOffset == 2L) {
                    entered.countDown()
                    check(release.await(10, TimeUnit.SECONDS)) { "Owned acknowledgment was not released" }
                }
            }
            try {
                receive.fixture.wire.eventsTogether {
                    data(receive.session, TransferFrame.Chunk(0, "ab".toByteArray()).encode())
                    data(receive.session, TransferFrame.Chunk(2, "cd".toByteArray()).encode())
                    data(receive.session, TransferFrame.Chunk(4, "ef".toByteArray()).encode())
                }
                assertTrue(entered.await(10, TimeUnit.SECONDS))
                val retirement = receive.fixture.controller.retire()
                release.countDown()
                assertTrue(retirement.get(10, TimeUnit.SECONDS).errors.isEmpty())
                assertWorkerStopped(receive.fixture.wire)
                assertEquals(listOf(0L, 2L), receive.checkpoints())
                assertEquals(listOf(receive.session), receive.fixture.wire.closed)
                SafTransferStorage(receive.context).receive(receive.binding).use { assertEquals(6L, it.nextOffset) }
                Fixture(generation = 8).use { replacement ->
                    assertTrue(replacement.wire.pollEntered.await(10, TimeUnit.SECONDS))
                    replacement.awaitActorIdle()
                    assertTrue(replacement.wire.written.isEmpty())
                    assertTrue(replacement.wire.closed.isEmpty())
                    assertEquals(8L, replacement.controller.snapshot().owner!!.accountGeneration)
                    assertEquals(listOf(0L, 2L), receive.checkpoints())
                }
            } finally { release.countDown() }
        }
    }

    private inner class ReceivingFixture(bytes: ByteArray) : Closeable {
        val session = "receiving-batch"
        val offer = TransferOffer("88".repeat(16), "received.txt", bytes.size.toLong(), transferSha256(bytes))
        val binding = TransferBinding("com.smallthingz.centeral.files.qa", ACCOUNT, PEER, DEVICE, offer)
        lateinit var context: Context
        lateinit var documents: TransferSafStorageTest.Documents
        lateinit var destination: Uri
        val fixture = Fixture(prepareContext = { captured ->
            context = captured
            documents = receiptProvider(captured)
            destination = documents.document("batch", "received.txt", ByteArray(0))
            SafTransferStorage(captured).receive(binding).use { it.chooseNewDestination(destination, DOCUMENT_FLAGS) }
        })
        val journal get() = File(context.noBackupFilesDir, "file-transfers-v1/in-${binding.storageKey()}/journal.json")
        val stage get() = File(journal.parentFile!!, "stage.bin")
        init {
            fixture.wire.incoming(session, offer = offer)
            await("receive destination") {
                fixture.controller.snapshot().entries.singleOrNull()?.phase == TransferPhase.AwaitingDestination
            }
            fixture.controller.acceptSavedDestination(session).get(10, TimeUnit.SECONDS)
            assertEquals(listOf(0L), checkpoints())
        }
        fun checkpoints(): List<Long> = fixture.wire.written.mapNotNull { (id, frame) ->
            if (id == session && frame is TransferFrame.Checkpoint) frame.nextOffset else null
        }
        override fun close() { try { fixture.close() } finally { documents.closePipes() } }
    }

    private fun receiptProvider(context: Context): TransferSafStorageTest.Documents =
        TransferSafStorageTest.Documents(File(context.noBackupFilesDir, "documents").also { check(it.mkdir()) }).also {
            it.attachInfo(context, android.content.pm.ProviderInfo().apply { authority = "transfer.fixture" })
            org.robolectric.shadows.ShadowContentResolver.registerProviderInternal("transfer.fixture", it)
        }

    private class Fixture(
        blockPoll: Boolean = false,
        cancelDocumentIo: (SafTransferStorage) -> Unit = { it.cancelPendingIo() },
        initialSelections: List<JSONObject> = emptyList(),
        prepareContext: (Context) -> Unit = {},
        scheduler: RecordingScheduler = RecordingScheduler(),
        generation: Long = 7,
        automatic: Boolean = false,
        startupReclaim: Boolean = false,
    ) : Closeable {
        private val directory = Files.createTempDirectory("centeral-transfer-actor-test-").toFile()
        private val context = object : ContextWrapper(RuntimeEnvironment.getApplication()) {
            override fun getApplicationContext(): Context = this
            override fun getNoBackupFilesDir(): File = directory
        }
        private val actorScheduler = scheduler
        val wire = FakeTransport(blockPoll, generation, automatic)
        val factoryCalls = AtomicInteger()
        init {
            if (initialSelections.isNotEmpty()) TransferQueueStore(context).write(initialSelections)
            prepareContext(context)
        }
        val controller = FileTransferController(context, ACCOUNT, generation, cancelDocumentIo, workerFactory = { scheduler }, automaticReceives = automatic, startupSavedReclaim = startupReclaim) { _, account, capturedGeneration ->
            assertEquals(ACCOUNT, account)
            assertEquals(generation, capturedGeneration)
            factoryCalls.incrementAndGet()
            wire
        }
        fun awaitActorIdle() {
            val reached = CountDownLatch(1)
            actorScheduler.execute { reached.countDown() }
            check(reached.await(10, TimeUnit.SECONDS)) { "Owned actor barrier did not complete" }
        }
        fun readSelections(): List<JSONObject> = TransferQueueStore(context).read()
        override fun close() {
            wire.releasePoll.countDown()
            actorScheduler.releaseContinuation.countDown()
            // No temp cleanup until the real actor has joined. Never signal its threads.
            controller.retire().get(10, TimeUnit.SECONDS)
            check(directory.deleteRecursively())
        }
    }

    private class FakeTransport(private val blockPoll: Boolean, generation: Long, automatic: Boolean = false) : TransferTransport {
        override val owner = TransferOwner(ACCOUNT, generation, if (automatic) "55".repeat(32) else if (generation == 7L) "fixed-provider-generation" else "replacement-provider-generation-$generation")
        override val appId = "com.smallthingz.centeral.files.qa"
        val openCalls = AtomicInteger()
        val recoveryCalls = AtomicInteger()
        val ownerCheckCalls = AtomicInteger()
        val pollCalls = AtomicInteger()
        val recipientPollCounts = CopyOnWriteArrayList<Int>()
        val failNextPoll = AtomicBoolean(false)
        val failedPollNumber = AtomicInteger()
        val accepted = CopyOnWriteArrayList<String>()
        val rejected = CopyOnWriteArrayList<String>()
        val closed = CopyOnWriteArrayList<String>()
        val written = CopyOnWriteArrayList<Pair<String, TransferFrame>>()
        val writeAttempts = CopyOnWriteArrayList<Pair<String, TransferFrame>>()
        val eventThread = AtomicReference<Thread?>()
        val pollEntered = CountDownLatch(1)
        val releasePoll = CountDownLatch(if (blockPoll) 1 else 0)
        private val records = CopyOnWriteArrayList<JSONObject>()
        private val peers = ConcurrentHashMap<String, TransferPeer>()
        @Volatile var failCloseAfterAttempt = false
        @Volatile var beforeWrite: ((String, TransferFrame) -> Unit)? = null
        @Volatile var beforePeer: ((String) -> Unit)? = null
        override fun register() = Unit
        override fun localDeviceId(): String = "44".repeat(32)
        override fun verifyCurrentOwner(): Boolean { ownerCheckCalls.incrementAndGet(); return true }
        override fun openOperation(intent: TransferOperationIntent): JSONObject {
            openCalls.incrementAndGet()
            error("These incoming and lifecycle cases must not admit an outgoing session")
        }
        override fun connectedRecipients(): List<TransferRecipient> {
            recipientPollCounts += pollCalls.get()
            return listOf(TransferRecipient(PEER, DEVICE))
        }
        override fun open(recipient: TransferRecipient, offer: TransferOffer): String {
            openCalls.incrementAndGet()
            return "unexpected-outgoing"
        }
        override fun peer(sessionId: String): TransferPeer {
            beforePeer?.invoke(sessionId)
            return requireNotNull(peers[sessionId])
        }
        @Volatile var automaticAllowed = true
        override fun automaticPeer(sessionId: String, binding: TransferBinding): String {
            check(automaticAllowed && peer(sessionId).accountId == ACCOUNT && binding.peerDevice == DEVICE)
            return localDeviceId()
        }
        override fun automaticSessionTerminal(sessionId: String, binding: TransferBinding) = sessionId in closed
        override fun automaticRecoveryDevice(binding: TransferBinding, attempts: List<AutomaticReceiveAttempt>): String {
            recoveryCalls.incrementAndGet()
            check(automaticAllowed && binding.appId == appId && binding.localAccount == ACCOUNT &&
                binding.peerAccount == ACCOUNT && binding.peerDevice == DEVICE)
            check(attempts == listOf(AutomaticReceiveAttempt("original", "66".repeat(32), 6)))
            return localDeviceId()
        }
        override fun accept(sessionId: String) { accepted += sessionId }
        override fun reject(sessionId: String) { rejected += sessionId }
        override fun close(sessionId: String) {
            closed += sessionId
            if (failCloseAfterAttempt) error("Owned test close outcome is unknown")
        }
        override fun write(sessionId: String, frame: TransferFrame) {
            writeAttempts += sessionId to frame
            beforeWrite?.invoke(sessionId, frame)
            written += sessionId to frame
        }
        override fun events(after: Long): List<TransferEventRecord> {
            eventThread.compareAndSet(null, Thread.currentThread())
            val pollNumber = pollCalls.incrementAndGet()
            pollEntered.countDown()
            check(releasePoll.await(10, TimeUnit.SECONDS)) { "Owned test poll was not released" }
            if (failNextPoll.compareAndSet(true, false)) {
                failedPollNumber.set(pollNumber)
                error("Owned test poll failed")
            }
            return synchronized(records) {
                records.filter { it.getLong("sequence") > after }.take(32)
                    .map { TransferEventRecord(it, it.has("item")) }
            }
        }
        fun eventsTogether(block: FakeTransport.() -> Unit) = synchronized(records) { block() }
        fun routeChanged(type: String) {
            require(type == "connection_changed" || type == "device_changed")
            record(JSONObject().put("type", type))
        }
        fun incoming(sessionId: String, validOffer: Boolean = true, peerOverride: TransferPeer? = null,
            offer: TransferOffer = TransferOffer("44".repeat(16), "report.txt", 0, transferSha256(ByteArray(0))),
            compact: Boolean = false) {
            peers[sessionId] = peerOverride ?: TransferPeer(sessionId, PEER, DEVICE, false)
            val metadata = if (validOffer) offer.metadata() else JSONObject().put(OFFER_METADATA_KEY, "{}")
            val event = JSONObject().put("type", "session_requested").put("id", sessionId)
                .put("owner_app", appId).put("protocol", TRANSFER_PROTOCOL)
                .put("transport", "reliable_stream").put("status", "requested").put("metadata", metadata)
            record(event, compact)
        }
        fun closedEvent(sessionId: String) = record(JSONObject().put("type", "session_changed")
            .put("id", sessionId).put("status", "closed"))
        fun data(sessionId: String, bytes: ByteArray) = record(JSONObject().put("type", "session_data")
            .put("session_id", sessionId).put("payload", org.json.JSONArray().apply {
                bytes.forEach { put(it.toInt() and 255) }
            }))
        fun compactData(sessionId: String, payload: String) = synchronized(records) {
            val body = JSONObject().put("session_id", sessionId).put("payload", payload)
            records += JSONObject().put("sequence", records.size + 1).put("created_at", 1)
                .put("item", JSONObject().put("session_data", body))
        }
        private fun record(event: JSONObject, compact: Boolean = false) = synchronized(records) {
            val row = JSONObject().put("sequence", records.size + 1).put("created_at", 1)
            records += if (compact) row.put("item", JSONObject().put("event", event)) else row.put("event", event)
        }
    }

    /** Observe the actual actor queue without replacing transport processing or relying on timing thresholds. */
    private class RecordingScheduler(
        private val holdSecondPoll: Boolean = false,
        private val delegate: ScheduledThreadPoolExecutor = ScheduledThreadPoolExecutor(1),
    ) : ScheduledExecutorService by delegate {
        val delays = CopyOnWriteArrayList<Long>()
        val continuationEntered = CountDownLatch(1)
        val releaseContinuation = CountDownLatch(if (holdSecondPoll) 1 else 0)
        private val pending = AtomicInteger()
        val maximumPending = AtomicInteger()
        override fun schedule(command: Runnable, delay: Long, unit: TimeUnit): ScheduledFuture<*> {
            val number = delays.size + 1
            delays += unit.toMillis(delay)
            maximumPending.accumulateAndGet(pending.incrementAndGet()) { left, right -> maxOf(left, right) }
            return delegate.schedule(Runnable {
                pending.decrementAndGet()
                if (holdSecondPoll && number == 2) {
                    continuationEntered.countDown()
                    check(releaseContinuation.await(10, TimeUnit.SECONDS)) { "Owned continuation was not released" }
                }
                command.run()
            }, delay, unit)
        }
    }

    private fun await(label: String, predicate: () -> Boolean) {
        val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
        while (!predicate()) {
            check(System.nanoTime() < deadline) { "Timed out waiting for $label" }
            Thread.sleep(5)
        }
    }

    private fun assertWorkerStopped(wire: FakeTransport) {
        val thread = requireNotNull(wire.eventThread.get())
        thread.join(TimeUnit.SECONDS.toMillis(10))
        assertFalse("Exact owned actor thread must stop after retirement", thread.isAlive)
    }

    companion object {
        private const val DOCUMENT_FLAGS = android.content.Intent.FLAG_GRANT_READ_URI_PERMISSION or
            android.content.Intent.FLAG_GRANT_WRITE_URI_PERMISSION
        private val ACCOUNT = "11".repeat(32)
        private val PEER = "22".repeat(32)
        private val DEVICE = "33".repeat(32)
    }
}
