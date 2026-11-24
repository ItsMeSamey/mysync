package com.smallthingz.centeral.transfer

import com.smallthingz.centeral.AccountOperation
import com.smallthingz.centeral.AccountOperationOwner
import com.smallthingz.centeral.Identity
import com.smallthingz.centeral.managedsync.ManagedRuntimeClosure
import java.util.concurrent.CompletableFuture
import java.util.concurrent.ConcurrentLinkedQueue
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executor
import java.util.concurrent.Executors
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicReference
import org.junit.Assert.*
import org.junit.Test

/** Real account serialization with explicit fake transfer/VPN/managed boundaries. No native claim. */
class TransferAccountCoordinatorTest {
    @Test fun bothFeaturesCloseBeforeAccountAdmissionAndStayHeldUntilActualCompletion() = fixture { f ->
        f.blockVpn = true
        val baseline = f.account.snapshot()
        val entered = CountDownLatch(1)
        val actionGate = f.gate()
        val actions = AtomicInteger()
        val oldUi = f.coordinator.subscribe { }
        assertTrue(f.coordinator.submit(AccountOperation.Logout) {
            actions.incrementAndGet(); entered.countDown()
            check(actionGate.await(5, TimeUnit.SECONDS))
            SIGNED_OUT
        })
        f.await { f.leases.single().stopEntered.count == 0L }
        assertNull(f.account.snapshot().operation)
        assertEquals(baseline.accountGeneration, f.account.snapshot().accountGeneration)
        assertFalse(f.coordinator.submit(AccountOperation.Restore) { error("Duplicate action") })
        f.transfers.retirement.complete(safe(listOf("Historical transfer outcome remains unknown")))
        f.drain()
        assertEquals(0, actions.get())
        assertNull(f.account.snapshot().operation)
        assertEquals(0, f.transfers.releases.size)
        oldUi.close()
        val recreatedUi = f.coordinator.subscribe { }
        try {
            f.leases.single().stopGate.countDown()
            f.await { entered.count == 0L }
            assertEquals(1, f.builtinCleanupCalls.get())
            assertEquals(AccountOperation.Logout, f.account.snapshot().operation)
            assertEquals(baseline.accountGeneration + 1, f.account.snapshot().accountGeneration)
            assertEquals(0, f.leases.single().closeCalls)
            assertEquals(0, f.transfers.releases.size)
            assertTrue(f.leases.single().blocksStarts)
            assertTrue(f.coordinator.snapshot().cleanupPending)
            assertFalse(f.coordinator.retryCleanup())
            actionGate.countDown()
            f.await { !f.coordinator.snapshot().cleanupPending }
            assertEquals(1, actions.get())
            assertEquals(SIGNED_OUT, f.account.snapshot().identity)
            assertEquals(1, f.transfers.retireCalls)
            assertEquals(listOf(f.transfers.retirement), f.transfers.releases)
            assertEquals(1, f.leases.single().closeCalls)
            assertFalse(f.leases.single().blocksStarts)
            assertTrue(f.transfers.listenCalls.isEmpty())
            f.drain() // Any retained observer delivery must not submit/release a second time.
            assertEquals(1, actions.get())
            assertEquals(1, f.leases.single().closeCalls)
        } finally { recreatedUi.close() }
    }

    @Test fun failedVpnStopDiscardsAccountActionAndExplicitRetryOnlyFinishesCleanup() {
        for (throws in listOf(false, true)) fixture { f ->
            f.vpnResults += { if (throws) error("VPN fixture close failed") else false }
            f.transfers.retirement.complete(safe())
            val actions = AtomicInteger()
            assertTrue(f.coordinator.submit(AccountOperation.Restore) { actions.incrementAndGet(); OTHER_ACCOUNT })
            f.await { f.coordinator.snapshot().canRetryCleanup }
            assertEquals(0, actions.get())
            assertEquals(SIGNED_IN, f.account.snapshot().identity)
            assertTrue(f.coordinator.snapshot().cleanupPending)
            assertFalse(f.coordinator.snapshot().cleanupRunning)
            assertNull(f.coordinator.snapshot().operation)
            assertNotNull(f.coordinator.snapshot().error)
            assertTrue(f.leases.single().blocksStarts)
            assertEquals(0, f.transfers.releases.size)
            assertFalse(f.coordinator.submit(AccountOperation.Logout) { error("Barrier bypass") })
            assertTrue(f.coordinator.retryCleanup())
            f.await { !f.coordinator.snapshot().cleanupPending }
            assertEquals(0, actions.get())
            assertEquals(2, f.leases.single().stopCalls.get())
            assertEquals(1, f.transfers.retireCalls)
            assertEquals(1, f.leases.single().closeCalls)
            assertEquals(SIGNED_IN, f.account.snapshot().identity)
            assertTrue(f.coordinator.snapshot().error.orEmpty().contains("not sent"))
            assertFalse(f.coordinator.retryCleanup())

            // Only a new explicit user action can now mutate the account.
            f.transfers.retirement = CompletableFuture.completedFuture(safe())
            f.managed.retirement = CompletableFuture.completedFuture(managedSafe())
            assertTrue(f.coordinator.submit(AccountOperation.Restore) { actions.incrementAndGet(); OTHER_ACCOUNT })
            f.await { !f.coordinator.snapshot().cleanupPending }
            assertEquals(1, actions.get())
            assertEquals(OTHER_ACCOUNT, f.account.snapshot().identity)
            assertEquals(2, f.leases.size)
        }
    }

    @Test fun unconfirmedTransferClosureCannotBePromotedToSafeShutdownByRetry() {
        for (exceptional in listOf(false, true)) fixture { f ->
            val baseline = f.account.snapshot()
            val actions = AtomicInteger()
            assertTrue(f.coordinator.submit(AccountOperation.Logout) { actions.incrementAndGet(); SIGNED_OUT })
            if (exceptional) f.transfers.retirement.completeExceptionally(IllegalStateException("Join result unavailable"))
            else f.transfers.retirement.complete(TransferRuntimeRetirement(listOf("worker still unconfirmed"), false, true))
            f.await { f.coordinator.snapshot().canRetryCleanup }
            assertEquals(0, actions.get())
            assertEquals(baseline.accountGeneration, f.account.snapshot().accountGeneration)
            assertTrue(f.leases.single().blocksStarts)
            assertEquals(0, f.leases.single().closeCalls)
            assertTrue(f.coordinator.retryCleanup())
            f.await { f.coordinator.snapshot().canRetryCleanup }
            assertEquals(1, f.leases.single().stopCalls.get()) // Already stopped exact slot is not restarted.
            assertEquals(1, f.transfers.retireCalls) // The unresolved exact receipt is retained.
            assertEquals(0, f.transfers.releases.size)
            assertEquals(0, actions.get())
        }
    }

    @Test fun changedAccountDuringCleanupRejectsOriginalActionAndReleasesOnlyItsBarriers() = fixture { f ->
        f.blockVpn = true
        val originalActions = AtomicInteger()
        assertTrue(f.coordinator.submit(AccountOperation.Logout) { originalActions.incrementAndGet(); SIGNED_OUT })
        f.await { f.leases.single().stopEntered.count == 0L }
        assertTrue(f.account.submit(AccountOperation.Restore) { OTHER_ACCOUNT })
        f.await { f.account.snapshot().operation == null && f.account.snapshot().identity == OTHER_ACCOUNT }
        f.transfers.retirement.complete(safe())
        f.leases.single().stopGate.countDown()
        f.await { !f.coordinator.snapshot().cleanupPending }
        assertEquals(0, originalActions.get())
        assertEquals(OTHER_ACCOUNT, f.account.snapshot().identity)
        assertEquals(1, f.leases.single().closeCalls)
        assertEquals(listOf(f.transfers.retirement), f.transfers.releases)
        assertTrue(f.coordinator.snapshot().error.orEmpty().contains("account changed"))
        assertEquals(OTHER_ACCOUNT, f.transfers.listenCalls.single().first)
        assertEquals(OTHER_ACCOUNT, f.managed.authenticatedCalls.single().first)
    }

    @Test fun actualAccountFailureSurvivesReleaseRetryWithoutReplayingTheAction() = fixture { f ->
        val firstRelease = CompletableFuture<Unit>()
        val secondRelease = CompletableFuture<Unit>()
        f.transfers.releaseReplies += firstRelease
        f.transfers.releaseReplies += secondRelease
        f.transfers.retirement.complete(safe())
        val actions = AtomicInteger()
        assertTrue(f.coordinator.submit(AccountOperation.Restore) { actions.incrementAndGet(); error("Restore failed") })
        f.await { f.transfers.releases.size == 1 }
        assertNull(f.account.snapshot().operation)
        assertEquals("Restore failed", f.account.snapshot().error)
        assertFalse(f.leases.single().blocksStarts)
        assertEquals(1, f.leases.single().closeCalls)
        assertEquals(1, f.managed.releases.size)
        firstRelease.completeExceptionally(IllegalStateException("Foreground release reply unavailable"))
        f.await { f.coordinator.snapshot().canRetryCleanup }
        assertEquals(1, actions.get())
        assertTrue(f.coordinator.retryCleanup())
        f.await { f.transfers.releases.size == 2 }
        assertTrue(f.coordinator.snapshot().cleanupRunning)
        assertEquals(1, f.leases.single().closeCalls)
        secondRelease.complete(Unit)
        f.await { !f.coordinator.snapshot().cleanupPending }
        assertEquals(1, actions.get())
        assertEquals(1, f.leases.single().stopCalls.get())
        assertEquals(1, f.leases.single().closeCalls)
        assertEquals(listOf(f.transfers.retirement, f.transfers.retirement), f.transfers.releases)
        assertEquals("Restore failed", f.coordinator.snapshot().error)
        assertEquals(SIGNED_IN, f.account.snapshot().identity)
        assertEquals(1, f.managed.releases.size)
    }

    @Test fun initialBusyAdmissionAndRejectedCleanupExecutorCannotRunAnAccountAction() = fixture { f ->
        val bootstrapGate = f.gate()
        val bootstrapEntered = CountDownLatch(1)
        assertTrue(f.account.submit(AccountOperation.Bootstrap) {
            bootstrapEntered.countDown(); check(bootstrapGate.await(5, TimeUnit.SECONDS)); SIGNED_IN
        })
        f.await { bootstrapEntered.count == 0L }
        assertFalse(f.coordinator.submit(AccountOperation.Logout) { error("Busy account must reject") })
        assertTrue(f.leases.isEmpty())
        assertEquals(0, f.transfers.retireCalls)
        bootstrapGate.countDown()
        f.await { f.account.snapshot().operation == null }
        f.rejectCleanup.set(true)
        f.transfers.retirement.complete(safe())
        val actions = AtomicInteger()
        assertTrue(f.coordinator.submit(AccountOperation.Logout) { actions.incrementAndGet(); SIGNED_OUT })
        f.await { f.coordinator.snapshot().canRetryCleanup }
        assertEquals(0, actions.get())
        assertEquals(0, f.leases.single().stopCalls.get())
        assertTrue(f.leases.single().blocksStarts)
        f.rejectCleanup.set(false)
        assertTrue(f.coordinator.retryCleanup())
        f.await { !f.coordinator.snapshot().cleanupPending }
        assertEquals(0, actions.get())
        assertEquals(SIGNED_IN, f.account.snapshot().identity)
        assertEquals(1, f.leases.single().stopCalls.get())
    }

    @Test fun managedSafetyWaitsOutsideAccountWorkerAndHistoryErrorsDoNotBlockTheAction() = fixture { f ->
        val managed = CompletableFuture<ManagedRuntimeClosure>()
        val release = CompletableFuture<Unit>()
        f.managed.retirement = managed
        f.managed.releaseReplies += release
        f.transfers.retirement.complete(safe())
        val actionGate = f.gate()
        val entered = CountDownLatch(1)
        val actions = AtomicInteger()
        assertTrue(f.coordinator.submit(AccountOperation.Restore) {
            actions.incrementAndGet(); entered.countDown()
            check(actionGate.await(5, TimeUnit.SECONDS))
            OTHER_ACCOUNT
        })
        f.await { f.leases.single().stopCalls.get() == 1 }
        f.drain()
        assertEquals(0, actions.get())
        assertNull(f.account.snapshot().operation)
        assertEquals(1, f.managed.retireCalls)
        managed.complete(managedSafe(listOf("Historical folder acknowledgement remains pending")))
        f.await { entered.count == 0L }
        assertEquals(1, actions.get())
        assertTrue(f.coordinator.snapshot().error.orEmpty().contains("Historical folder"))
        assertTrue(f.managed.releases.isEmpty())
        assertTrue(f.leases.single().blocksStarts)
        actionGate.countDown()
        f.await { f.managed.releases.size == 1 }
        assertEquals(listOf(managed), f.managed.releases)
        assertTrue(f.coordinator.snapshot().cleanupPending)
        assertTrue(f.managed.authenticatedCalls.isEmpty())
        assertFalse(f.coordinator.retryCleanup())
        release.complete(Unit)
        f.await { !f.coordinator.snapshot().cleanupPending }
        assertEquals(OTHER_ACCOUNT, f.managed.authenticatedCalls.single().first)
        assertEquals(f.account.snapshot().accountGeneration, f.managed.authenticatedCalls.single().second)
        assertTrue(f.coordinator.snapshot().error.orEmpty().contains("Historical folder"))
    }

    @Test fun eachUnsafeManagedFlagOrExceptionalFutureDiscardsActionAndRetriesTheExactOwner() {
        val outcomes = listOf(
            ManagedRuntimeClosure(false, true, true, emptyList()),
            ManagedRuntimeClosure(true, false, true, emptyList()),
            ManagedRuntimeClosure(true, true, false, emptyList()),
            null,
        )
        outcomes.forEach { outcome -> fixture { f ->
            val original = CompletableFuture<ManagedRuntimeClosure>()
            val retry = CompletableFuture<ManagedRuntimeClosure>()
            f.managed.retirement = original
            f.managed.retryReplies += retry
            f.transfers.retirement.complete(safe())
            val actions = AtomicInteger()
            assertTrue(f.coordinator.submit(AccountOperation.Logout) { actions.incrementAndGet(); SIGNED_OUT })
            if (outcome == null) original.completeExceptionally(IllegalStateException("Managed release outcome unknown"))
            else original.complete(outcome)
            f.await { f.coordinator.snapshot().canRetryCleanup }
            assertEquals(0, actions.get())
            assertEquals(1, f.leases.single().stopCalls.get())
            assertEquals(1, f.transfers.retireCalls)
            assertTrue(f.transfers.releases.isEmpty())
            assertTrue(f.managed.releases.isEmpty())
            assertTrue(f.coordinator.retryCleanup())
            assertEquals(listOf(original), f.managed.retries)
            assertTrue(f.coordinator.snapshot().cleanupRunning)
            assertFalse(original.isCancelled)
            retry.complete(managedSafe())
            f.await { !f.coordinator.snapshot().cleanupPending }
            assertEquals(0, actions.get())
            assertEquals(1, f.managed.retireCalls)
            assertEquals(listOf(retry), f.managed.releases)
            assertEquals(1, f.leases.single().closeCalls)
            assertEquals(SIGNED_IN, f.managed.authenticatedCalls.single().first)
            assertTrue(f.coordinator.snapshot().error.orEmpty().contains("not sent"))
        } }
    }

    @Test fun synchronousCleanupFailuresStillAttemptEveryFeatureBeforeExplicitAbortRelease() = fixture { f ->
        f.transfers.retireFailure = IllegalStateException("Transfer admission failed")
        f.managed.retireFailure = IllegalStateException("Managed admission failed")
        val actions = AtomicInteger()
        assertTrue(f.coordinator.submit(AccountOperation.Restore) { actions.incrementAndGet(); OTHER_ACCOUNT })
        f.await { f.coordinator.snapshot().canRetryCleanup }
        assertEquals(1, f.transfers.retireCalls)
        assertEquals(1, f.managed.retireCalls)
        assertEquals(1, f.leases.single().stopCalls.get())
        assertEquals(0, actions.get())
        assertTrue(f.coordinator.snapshot().error.orEmpty().contains("Transfer admission failed"))
        assertTrue(f.coordinator.snapshot().error.orEmpty().contains("Managed admission failed"))
        f.transfers.retireFailure = null
        f.managed.retireFailure = null
        f.transfers.retirement.complete(safe())
        assertTrue(f.coordinator.retryCleanup())
        f.await { !f.coordinator.snapshot().cleanupPending }
        assertEquals(2, f.transfers.retireCalls)
        assertEquals(2, f.managed.retireCalls)
        assertEquals(1, f.leases.single().stopCalls.get())
        assertEquals(0, actions.get())
        assertEquals(SIGNED_IN, f.account.snapshot().identity)
    }

    @Test fun failedManagedBarrierReleaseNeverRepeatsSuccessfulTransferOrVpnRelease() = fixture { f ->
        f.transfers.retirement.complete(safe())
        val first = CompletableFuture<Unit>()
        val second = CompletableFuture<Unit>()
        f.managed.releaseReplies += first
        f.managed.releaseReplies += second
        val actions = AtomicInteger()
        assertTrue(f.coordinator.submit(AccountOperation.Restore) { actions.incrementAndGet(); OTHER_ACCOUNT })
        f.await { f.managed.releases.size == 1 }
        assertEquals(1, f.transfers.releases.size)
        assertEquals(1, f.leases.single().closeCalls)
        assertTrue(f.managed.authenticatedCalls.isEmpty())
        first.completeExceptionally(IllegalStateException("Managed barrier release uncertain"))
        f.await { f.coordinator.snapshot().canRetryCleanup }
        assertTrue(f.coordinator.retryCleanup())
        assertEquals(2, f.managed.releases.size)
        assertEquals(1, f.transfers.releases.size)
        assertEquals(1, f.leases.single().closeCalls)
        assertTrue(f.managed.retries.isEmpty())
        second.complete(Unit)
        f.await { !f.coordinator.snapshot().cleanupPending }
        assertEquals(listOf(f.managed.retirement, f.managed.retirement), f.managed.releases)
        assertEquals(1, actions.get())
        assertEquals(OTHER_ACCOUNT, f.managed.authenticatedCalls.single().first)
    }

    @Test fun failedVpnReleaseDoesNotSkipManagedReleaseOrAllowRetryWhileItsFutureRuns() = fixture { f ->
        f.transfers.retirement.complete(safe())
        val managedRelease = CompletableFuture<Unit>()
        f.managed.releaseReplies += managedRelease
        f.vpnCloseResults += { error("VPN barrier release failed") }
        val actions = AtomicInteger()
        assertTrue(f.coordinator.submit(AccountOperation.Logout) { actions.incrementAndGet(); SIGNED_OUT })
        f.await { f.managed.releases.size == 1 }
        assertEquals(1, f.leases.single().closeCalls)
        assertTrue(f.leases.single().blocksStarts)
        assertTrue(f.coordinator.snapshot().cleanupRunning)
        assertFalse(f.coordinator.retryCleanup())
        managedRelease.complete(Unit)
        f.await { f.coordinator.snapshot().canRetryCleanup }
        assertTrue(f.coordinator.retryCleanup())
        f.await { !f.coordinator.snapshot().cleanupPending }
        assertEquals(2, f.leases.single().closeCalls)
        assertEquals(1, f.managed.releases.size)
        assertEquals(1, f.transfers.releases.size)
        assertEquals(1, actions.get())
        assertTrue(f.managed.authenticatedCalls.isEmpty())
    }

    @Test fun obsoleteAuthenticatedFailureCannotReplaceTheNextTransitionState() = fixture { f ->
        f.transfers.retirement.complete(safe())
        val attached = CompletableFuture<Unit>()
        f.managed.authenticatedReply = attached
        assertTrue(f.coordinator.submit(AccountOperation.Restore) { OTHER_ACCOUNT })
        f.await { !f.coordinator.snapshot().cleanupPending }
        assertEquals(OTHER_ACCOUNT, f.managed.authenticatedCalls.single().first)
        f.transfers.retirement = CompletableFuture()
        f.managed.retirement = CompletableFuture.completedFuture(managedSafe())
        assertTrue(f.coordinator.submit(AccountOperation.Logout) { SIGNED_OUT })
        attached.completeExceptionally(IllegalStateException("Obsolete managed attach failure"))
        f.drain()
        assertTrue(f.coordinator.snapshot().cleanupPending)
        assertEquals(AccountOperation.Logout, f.coordinator.snapshot().operation)
        assertFalse(f.coordinator.snapshot().error.orEmpty().contains("Obsolete"))
        f.transfers.retirement.complete(safe())
        f.await { !f.coordinator.snapshot().cleanupPending }
        assertEquals(SIGNED_OUT, f.account.snapshot().identity)
    }

    @Test fun obsoleteAttachmentFailureCannotAlterCompletedAbortAtTheSameAccountEpoch() = fixture { f ->
        f.transfers.retirement.complete(safe())
        val oldAttachment = CompletableFuture<Unit>()
        f.managed.authenticatedReply = oldAttachment
        assertTrue(f.coordinator.submit(AccountOperation.Restore) { OTHER_ACCOUNT })
        f.await { !f.coordinator.snapshot().cleanupPending }
        val epoch = f.account.snapshot().accountGeneration
        f.managed.authenticatedReply = CompletableFuture.completedFuture(Unit)
        f.transfers.retirement = CompletableFuture.completedFuture(safe())
        f.managed.retirement = CompletableFuture.completedFuture(managedSafe())
        f.vpnResults.add { false }
        val actions = AtomicInteger()
        assertTrue(f.coordinator.submit(AccountOperation.Logout) { actions.incrementAndGet(); SIGNED_OUT })
        f.await { f.coordinator.snapshot().canRetryCleanup }
        assertTrue(f.coordinator.retryCleanup())
        f.await { !f.coordinator.snapshot().cleanupPending }
        val completedAbort = f.coordinator.snapshot()
        assertTrue(completedAbort.error.orEmpty().contains("not sent"))
        assertEquals(epoch, f.account.snapshot().accountGeneration)
        assertEquals(0, actions.get())
        oldAttachment.completeExceptionally(IllegalStateException("Obsolete managed attach failure"))
        f.drain()
        assertEquals(completedAbort, f.coordinator.snapshot())
    }

    @Test fun reentrantTransitionAfterTransferAttachmentFailurePreventsOldManagedAttachment() = fixture { f ->
        f.transfers.retirement.complete(safe())
        f.transfers.listenFailure = IllegalStateException("Transfer attach failed")
        var admittedAgain = false
        val subscription = f.coordinator.subscribe { state ->
            if (!admittedAgain && !state.cleanupPending && state.error.orEmpty().contains("Transfer attach failed")) {
                admittedAgain = true
                f.transfers.retirement = CompletableFuture()
                f.managed.retirement = CompletableFuture.completedFuture(managedSafe())
                check(f.coordinator.submit(AccountOperation.Logout) { SIGNED_OUT })
            }
        }
        try {
            assertTrue(f.coordinator.submit(AccountOperation.Restore) { OTHER_ACCOUNT })
            f.await { admittedAgain }
            assertTrue(f.coordinator.snapshot().cleanupPending)
            assertTrue(f.managed.authenticatedCalls.isEmpty())
            f.transfers.retirement.complete(safe())
            f.await { !f.coordinator.snapshot().cleanupPending }
            assertEquals(SIGNED_OUT, f.account.snapshot().identity)
            assertTrue(f.managed.authenticatedCalls.isEmpty())
        } finally { subscription.close() }
    }

    @Test fun throwingTransferReleaseStillAttemptsBothOtherExactBarriers() = fixture { f ->
        f.transfers.retirement.complete(safe())
        f.transfers.releaseFailure = IllegalStateException("Transfer barrier release threw")
        val actions = AtomicInteger()
        assertTrue(f.coordinator.submit(AccountOperation.Restore) { actions.incrementAndGet(); OTHER_ACCOUNT })
        f.await { f.coordinator.snapshot().canRetryCleanup }
        assertEquals(1, f.managed.releases.size)
        assertEquals(1, f.leases.single().closeCalls)
        assertTrue(f.managed.authenticatedCalls.isEmpty())
        f.transfers.releaseFailure = null
        assertTrue(f.coordinator.retryCleanup())
        f.await { !f.coordinator.snapshot().cleanupPending }
        assertEquals(2, f.transfers.releases.size)
        assertEquals(1, f.managed.releases.size)
        assertEquals(1, f.leases.single().closeCalls)
        assertEquals(1, actions.get())
    }

    private class Fixture : AutoCloseable {
        val uiThread = Thread.currentThread()
        val accountThread = AtomicReference<Thread>()
        private val posts = LinkedBlockingQueue<() -> Unit>()
        private val gates = CopyOnWriteArrayList<CountDownLatch>()
        val builtinCleanupCalls = AtomicInteger()
        val rejectCleanup = AtomicBoolean(false)
        val leases = mutableListOf<Lease>()
        val vpnResults = ConcurrentLinkedQueue<() -> Boolean>()
        val vpnCloseResults = ConcurrentLinkedQueue<() -> Unit>()
        var blockVpn = false
        private val cleanup = Executors.newSingleThreadExecutor { task -> Thread(task, "AccountCoordinatorTest-cleanup") }
        val transfers = Transfers()
        val managed = Managed(this)
        val account = AccountOperationOwner(
            bootstrap = { accountThread.set(Thread.currentThread()); SIGNED_IN },
            signedOut = SIGNED_OUT,
            dispatch = { posts.add(it) },
        )
        val coordinator: TransferAccountCoordinator
        init {
            check(account.reconcile())
            await { account.snapshot().identity == SIGNED_IN && account.snapshot().operation == null }
            coordinator = TransferAccountCoordinator(
                account = account,
                transfers = transfers,
                managed = managed,
                beginVpnTransition = { Lease(this, blockVpn).also { leases += it } },
                post = { posts.add(it); Unit },
                checkUiThread = { check(Thread.currentThread() === uiThread) },
                cleanupExecutor = Executor { task ->
                    if (rejectCleanup.get()) throw RejectedExecutionException("Fixture cleanup executor rejected")
                    cleanup.execute(task)
                },
            )
        }
        fun gate() = CountDownLatch(1).also { gates += it }
        fun drain() {
            check(Thread.currentThread() === uiThread)
            while (true) (posts.poll() ?: break).invoke()
        }
        fun await(predicate: () -> Boolean) {
            val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(3)
            while (true) {
                drain()
                if (predicate()) return
                check(System.nanoTime() < deadline) { "Coordinator fixture did not reach the expected state" }
                Thread.sleep(1)
            }
        }
        override fun close() {
            gates.forEach { it.countDown() }
            leases.forEach { it.stopGate.countDown() }
            transfers.retirement.complete(safe())
            transfers.releaseReplies.forEach { it.complete(Unit) }
            managed.retirement.complete(managedSafe())
            managed.retryReplies.forEach { it.complete(managedSafe()) }
            managed.releaseReplies.forEach { it.complete(Unit) }
            try {
                drain()
                cleanup.shutdown()
                check(cleanup.awaitTermination(5, TimeUnit.SECONDS)) { "Owned cleanup executor did not finish" }
                drain()
                await { account.snapshot().operation == null }
            } finally {
                account.close()
                val worker = checkNotNull(accountThread.get())
                worker.join(TimeUnit.SECONDS.toMillis(5))
                check(!worker.isAlive) { "Owned account worker did not finish" }
                if (!cleanup.isShutdown) cleanup.shutdown()
                check(cleanup.awaitTermination(5, TimeUnit.SECONDS)) { "Owned cleanup executor remains live" }
            }
        }
    }

    private class Lease(private val fixture: Fixture, blocked: Boolean) : AccountTransitionVpnLease {
        val stopEntered = CountDownLatch(1)
        val stopGate = CountDownLatch(if (blocked) 1 else 0)
        val stopCalls = AtomicInteger()
        var closeCalls = 0
        var blocksStarts = true
        override fun stopAndAwait(timeoutMillis: Long): Boolean {
            check(timeoutMillis in 1L..60_000L)
            check(Thread.currentThread() !== fixture.uiThread)
            check(Thread.currentThread() !== fixture.accountThread.get())
            stopCalls.incrementAndGet()
            stopEntered.countDown()
            check(stopGate.await(5, TimeUnit.SECONDS)) { "VPN fixture gate did not release" }
            // This would deadlock or reject if cleanup ran on/behind the admitted account operation.
            fixture.account.executeBuiltin(eligible = { it.operation == null }) {
                fixture.builtinCleanupCalls.incrementAndGet()
            }
            return fixture.vpnResults.poll()?.invoke() ?: true
        }
        override fun close() {
            check(Thread.currentThread() === fixture.uiThread)
            closeCalls++
            fixture.vpnCloseResults.poll()?.invoke()
            check(blocksStarts) { "VPN lease released more than once" }
            blocksStarts = false
        }
    }

    private class Transfers : AccountTransitionTransfers {
        var retirement = CompletableFuture<TransferRuntimeRetirement>()
        var retireCalls = 0
        var retireFailure: Throwable? = null
        var releaseFailure: Throwable? = null
        var listenFailure: Throwable? = null
        val releases = mutableListOf<CompletableFuture<TransferRuntimeRetirement>>()
        val releaseReplies = ConcurrentLinkedQueue<CompletableFuture<Unit>>()
        val listenCalls = mutableListOf<Pair<Identity, Long>>()
        override fun retire(): CompletableFuture<TransferRuntimeRetirement> {
            retireCalls++
            retireFailure?.let { throw it }
            return retirement
        }
        override fun release(retirement: CompletableFuture<TransferRuntimeRetirement>): CompletableFuture<Unit> {
            releases += retirement
            releaseFailure?.let { throw it }
            return releaseReplies.poll() ?: CompletableFuture.completedFuture(Unit)
        }
        override fun listen(identity: Identity, accountGeneration: Long) {
            listenCalls += identity to accountGeneration
            listenFailure?.let { throw it }
        }
    }

    private class Managed(private val fixture: Fixture) : AccountTransitionManaged {
        var retirement = CompletableFuture.completedFuture(managedSafe())
        var retireCalls = 0
        var retireFailure: Throwable? = null
        val retries = mutableListOf<CompletableFuture<ManagedRuntimeClosure>>()
        val retryReplies = ConcurrentLinkedQueue<CompletableFuture<ManagedRuntimeClosure>>()
        val releases = mutableListOf<CompletableFuture<ManagedRuntimeClosure>>()
        val releaseReplies = ConcurrentLinkedQueue<CompletableFuture<Unit>>()
        val authenticatedCalls = mutableListOf<Pair<Identity, Long>>()
        var authenticatedReply = CompletableFuture.completedFuture(Unit)
        override fun retire(): CompletableFuture<ManagedRuntimeClosure> {
            check(Thread.currentThread() === fixture.uiThread && Thread.currentThread() !== fixture.accountThread.get())
            check(fixture.account.snapshot().operation == null)
            retireCalls++
            retireFailure?.let { throw it }
            return retirement
        }
        override fun retryCleanup(retirement: CompletableFuture<ManagedRuntimeClosure>): CompletableFuture<ManagedRuntimeClosure> {
            check(Thread.currentThread() === fixture.uiThread && Thread.currentThread() !== fixture.accountThread.get())
            check(retirement === this.retirement && retirement.isDone)
            retries += retirement
            return (retryReplies.poll() ?: CompletableFuture.completedFuture(managedSafe())).also { this.retirement = it }
        }
        override fun transitionCompleted(retirement: CompletableFuture<ManagedRuntimeClosure>): CompletableFuture<Unit> {
            check(Thread.currentThread() === fixture.uiThread)
            check(retirement === this.retirement)
            val outcome = checkNotNull(retirement.getNow(null))
            check(outcome.joined && outcome.nativeReleased && outcome.foregroundReleased)
            releases += retirement
            return releaseReplies.poll() ?: CompletableFuture.completedFuture(Unit)
        }
        override fun authenticated(identity: Identity, accountGeneration: Long): CompletableFuture<Unit> {
            check(Thread.currentThread() === fixture.uiThread)
            val current = fixture.account.snapshot()
            check(identity.authenticated && current.identity == identity && current.accountGeneration == accountGeneration && current.operation == null)
            authenticatedCalls += identity to accountGeneration
            return authenticatedReply
        }
    }

    private fun fixture(block: (Fixture) -> Unit) {
        val fixture = Fixture()
        try { block(fixture) } finally { fixture.close() }
    }
    companion object {
        private val SIGNED_IN = Identity(true, "a".repeat(64))
        private val OTHER_ACCOUNT = Identity(true, "b".repeat(64))
        private val SIGNED_OUT = Identity(false)
        private fun safe(errors: List<String> = emptyList()) = TransferRuntimeRetirement(errors, true, true)
        private fun managedSafe(errors: List<String> = emptyList()) = ManagedRuntimeClosure(true, true, true, errors)
    }
}
