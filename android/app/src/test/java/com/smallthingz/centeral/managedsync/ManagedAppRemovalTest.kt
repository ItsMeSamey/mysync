package com.smallthingz.centeral.managedsync

import com.smallthingz.centeral.AccountOperation
import com.smallthingz.centeral.AccountOperationOwner
import com.smallthingz.centeral.AppRemoveConfirmationController
import com.smallthingz.centeral.AppRemoveTarget
import com.smallthingz.centeral.BuildConfig
import com.smallthingz.centeral.DashboardRequest
import com.smallthingz.centeral.Identity
import com.smallthingz.centeral.PreparedDashboardOutcome
import com.smallthingz.centeral.preparedDashboardCleanupContext
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicReference
import org.junit.Assert.*
import org.junit.Test

class ManagedAppRemovalTest {
    @Test fun cancelledReviewCannotCompleteOrReopenConfirmation() {
        val gate = AppRemovalReviewGate()
        val token = checkNotNull(gate.begin())
        assertTrue(gate.cancel(token))
        assertFalse(gate.accepts(token))
        assertFalse(gate.complete(token))
    }

    @Test fun newerReviewRejectsOlderCompletionWithoutConsumingTheNewToken() {
        val gate = AppRemovalReviewGate()
        val old = checkNotNull(gate.begin())
        val current = checkNotNull(gate.begin())
        assertFalse(gate.complete(old))
        assertFalse(gate.cancel(old))
        assertTrue(gate.accepts(current))
        assertTrue(gate.complete(current))
        assertFalse(gate.complete(current))
    }

    @Test fun disposedReviewGateRejectsLateCompletionAndFurtherLoads() {
        val gate = AppRemovalReviewGate()
        val token = checkNotNull(gate.begin())
        gate.invalidate()
        assertFalse(gate.complete(token))
        assertNull(gate.begin())
    }

    @Test fun admittedCleanupUsesAccountWorkerWithoutDeadlockAndSurvivesUiDetach() = fixture { f ->
        val prepareGate = f.gate()
        val releaseGate = f.gate()
        val prepared = CountDownLatch(1)
        val releasing = CountDownLatch(1)
        val actions = AtomicInteger()
        val cleanupRequests = AtomicInteger()
        val removal = ManagedAppRemoval { identity, epoch ->
            assertEquals(ACCOUNT, identity)
            assertEquals(f.epoch, epoch)
            f.preparationThread.set(Thread.currentThread())
            assertNotSame(f.accountThread.get(), Thread.currentThread())
            ManagedRemovalRuntime(PROVIDER) { appId, onOwned ->
                assertEquals("sample.app", appId)
                runBlocking(preparedDashboardCleanupContext()) {
                    withContext(Dispatchers.Default) {
                        f.owner.executeBuiltin(eligible = { it.identity == identity && it.accountGeneration == epoch }, preparedCleanup = true) {
                            assertSame(f.accountThread.get(), Thread.currentThread())
                            cleanupRequests.incrementAndGet()
                        }
                    }
                }
                expectFailure { f.owner.executeBuiltin(eligible = { true }) { fail("generic operation used identity permission") } }
                expectFailure { f.owner.executeBuiltin(eligible = { it.identity == OTHER }, preparedCleanup = true) { fail("stale owner entered") } }
                prepared.countDown()
                check(prepareGate.await(5, TimeUnit.SECONDS))
                onOwned(ManagedRemovalLease {
                    f.owner.executeBuiltin(eligible = { it.identity == identity && it.accountGeneration == epoch }, preparedCleanup = true) {
                        cleanupRequests.incrementAndGet()
                    }
                    releasing.countDown()
                    check(releaseGate.await(5, TimeUnit.SECONDS))
                })
            }
        }
        assertTrue(removal.submit(f.owner, ACCOUNT, f.epoch, f.token, "sample.app") {
            assertSame(f.accountThread.get(), Thread.currentThread())
            expectFailure { f.owner.executeBuiltin(eligible = { true }) { fail("recursive worker entry") } }
            actions.incrementAndGet(); PreparedDashboardOutcome.Completed()
        })
        assertTrue(prepared.await(5, TimeUnit.SECONDS))
        expectFailure { f.owner.close() }
        expectFailure { f.owner.executeBuiltin(eligible = { true }, preparedCleanup = true) { fail("unrelated identity read entered") } }
        assertFalse(f.owner.submit(AccountOperation.Logout) { OTHER })
        assertFalse(f.owner.submitDashboard(ACCOUNT, f.token, DashboardRequest.Mutation) { fail("concurrent mutation"); null })
        f.owner.detachDashboardUi(f.token)
        prepareGate.countDown()
        assertTrue(releasing.await(5, TimeUnit.SECONDS))
        expectFailure { f.owner.close() }
        assertEquals(1, actions.get())
        assertTrue(f.owner.snapshot().dashboard.cleanupPending)
        assertFalse(f.owner.submit(AccountOperation.Restore) { OTHER })
        releaseGate.countDown()
        f.await { f.owner.snapshot().dashboard.operation == null }
        assertEquals(2, cleanupRequests.get())
        assertNull(f.owner.snapshot().dashboard.error)
    }

    @Test fun failedPreparationRetriesRetainedRuntimeAndDiscardsUnregister() = fixture { f ->
        val acquisitions = AtomicInteger()
        val stops = AtomicInteger()
        val releases = AtomicInteger()
        val actions = AtomicInteger()
        val removal = ManagedAppRemoval { _, _ ->
            f.preparationThread.set(Thread.currentThread())
            acquisitions.incrementAndGet()
            ManagedRemovalRuntime(PROVIDER) { _, onOwned ->
                if (stops.incrementAndGet() == 1) error("Original folder cleanup failed")
                onOwned(ManagedRemovalLease { releases.incrementAndGet() })
            }
        }
        assertTrue(removal.submit(f.owner, ACCOUNT, f.epoch, f.token, "sample.app") { actions.incrementAndGet(); PreparedDashboardOutcome.Completed() })
        f.await { f.owner.snapshot().dashboard.canRetryCleanup }
        assertFalse(f.owner.retryDashboardCleanup(OTHER, f.epoch))
        assertFalse(f.owner.retryDashboardCleanup(ACCOUNT, f.epoch + 1))
        assertTrue(f.owner.retryDashboardCleanup(ACCOUNT, f.epoch))
        f.await { f.owner.snapshot().dashboard.operation == null }
        assertEquals(1, acquisitions.get())
        assertEquals(2, stops.get())
        assertEquals(1, releases.get())
        assertEquals(0, actions.get())
        assertTrue(f.owner.snapshot().dashboard.error.orEmpty().contains("not sent"))
    }

    @Test fun returnedLeaseSurvivesPreparationExceptionWithoutSecondStopOrAction() = fixture { f ->
        val stops = AtomicInteger()
        val releases = AtomicInteger()
        val actions = AtomicInteger()
        val removal = ManagedAppRemoval { _, _ ->
            f.preparationThread.set(Thread.currentThread())
            ManagedRemovalRuntime(PROVIDER) { _, onOwned ->
                stops.incrementAndGet()
                onOwned(ManagedRemovalLease { releases.incrementAndGet() })
                error("Return was interrupted after lease ownership")
            }
        }
        assertTrue(removal.submit(f.owner, ACCOUNT, f.epoch, f.token, "sample.app") { actions.incrementAndGet(); PreparedDashboardOutcome.Completed() })
        f.await { f.owner.snapshot().dashboard.canRetryCleanup }
        assertTrue(f.owner.retryDashboardCleanup(ACCOUNT, f.epoch))
        f.await { f.owner.snapshot().dashboard.operation == null }
        assertEquals(1, stops.get())
        assertEquals(1, releases.get())
        assertEquals(0, actions.get())
    }

    @Test fun terminalUnregisterFailureSurvivesExactReleaseRetryWithoutReplay() = fixture { f ->
        val actions = AtomicInteger()
        val releases = AtomicInteger()
        val stops = AtomicInteger()
        val removal = ManagedAppRemoval { _, _ ->
            f.preparationThread.set(Thread.currentThread())
            ManagedRemovalRuntime(PROVIDER) { _, onOwned ->
                stops.incrementAndGet()
                onOwned(ManagedRemovalLease { if (releases.incrementAndGet() == 1) error("Lease release failed") })
            }
        }
        assertTrue(removal.submit(f.owner, ACCOUNT, f.epoch, f.token, "sample.app") {
            actions.incrementAndGet(); PreparedDashboardOutcome.Completed("Original unregister reply failed")
        })
        f.await { f.owner.snapshot().dashboard.canRetryCleanup }
        assertTrue(f.owner.snapshot().dashboard.error.orEmpty().contains("Original unregister"))
        assertTrue(f.owner.snapshot().dashboard.error.orEmpty().contains("Lease release"))
        assertFalse(f.owner.submit(AccountOperation.Logout) { OTHER })
        assertTrue(f.owner.retryDashboardCleanup(ACCOUNT, f.epoch))
        f.await { f.owner.snapshot().dashboard.operation == null }
        assertEquals(1, stops.get())
        assertEquals(1, actions.get())
        assertEquals(2, releases.get())
        assertEquals("Original unregister reply failed", f.owner.snapshot().dashboard.error)
    }

    @Test fun unavailableOwnerBeforeStopDoesNotInventCleanupDebtOrBlockAccountRepair() = fixture { f ->
        val actions = AtomicInteger()
        val removal = ManagedAppRemoval { _, _ ->
            f.preparationThread.set(Thread.currentThread())
            error("The original managed owner is unavailable")
        }
        assertTrue(removal.submit(f.owner, ACCOUNT, f.epoch, f.token, "sample.app") { actions.incrementAndGet(); PreparedDashboardOutcome.Completed() })
        f.await { f.owner.snapshot().dashboard.operation == null }
        assertFalse(f.owner.snapshot().dashboard.cleanupPending)
        assertFalse(f.owner.retryDashboardCleanup(ACCOUNT, f.epoch))
        assertTrue(f.owner.snapshot().dashboard.error.orEmpty().contains("original managed owner"))
        assertEquals(0, actions.get())
        assertTrue(f.owner.submit(AccountOperation.Logout) { OTHER })
        f.await { f.owner.snapshot().identity == OTHER && f.owner.snapshot().operation == null }
    }

    @Test fun builtInRemovalIsRejectedBeforeAnyCleanupOrUnregister() = fixture { f ->
        val acquired = AtomicInteger()
        val actions = AtomicInteger()
        val removal = ManagedAppRemoval { _, _ -> acquired.incrementAndGet(); error("must not acquire") }
        assertFalse(removal.submit(f.owner, ACCOUNT, f.epoch, f.token, BuildConfig.BUILTIN_SYNC_APP_ID) {
            actions.incrementAndGet(); PreparedDashboardOutcome.Completed()
        })
        assertEquals(0, acquired.get())
        assertEquals(0, actions.get())
        assertNull(f.owner.snapshot().dashboard.operation)
        assertEquals("Manage this built-in service from Files or Network.", f.owner.snapshot().dashboard.error)
    }

    @Test fun staleAccountEpochAndDetachedTokenNeverAcquireManagedRuntime() = fixture { f ->
        val acquired = AtomicInteger()
        val removal = ManagedAppRemoval { _, _ -> acquired.incrementAndGet(); error("must not acquire") }
        assertFalse(removal.submit(f.owner, OTHER, f.epoch, f.token, "sample.app") { PreparedDashboardOutcome.Completed() })
        assertFalse(removal.submit(f.owner, ACCOUNT, f.epoch + 1, f.token, "sample.app") { PreparedDashboardOutcome.Completed() })
        f.owner.detachDashboardUi(f.token)
        assertFalse(removal.submit(f.owner, ACCOUNT, f.epoch, f.token, "sample.app") { PreparedDashboardOutcome.Completed() })
        assertEquals(0, acquired.get())
        assertNull(f.owner.snapshot().dashboard.operation)
    }

    @Test fun dismissingOwnedConfirmationKeepsProcessCleanupReservation() = fixture { f ->
        val actions = AtomicInteger()
        val stops = AtomicInteger()
        val removal = ManagedAppRemoval { _, _ ->
            f.preparationThread.set(Thread.currentThread())
            ManagedRemovalRuntime(PROVIDER) { _, onOwned ->
                if (stops.incrementAndGet() == 1) error("Cleanup needs retry")
                onOwned(ManagedRemovalLease {})
            }
        }
        val target = AppRemoveTarget("sample.app", "Sample")
        val confirmation = AppRemoveConfirmationController(ACCOUNT.publicId, f.epoch, f.token)
        assertTrue(confirmation.open(target))
        assertTrue(confirmation.confirm(checkNotNull(confirmation.snapshot()), ACCOUNT.publicId, f.epoch,
            f.token, target, true) { appId ->
            removal.submit(f.owner, ACCOUNT, f.epoch, f.token, appId) { actions.incrementAndGet(); PreparedDashboardOutcome.Completed() }
        })
        f.await { f.owner.snapshot().dashboard.canRetryCleanup }
        val feedback = checkNotNull(confirmation.snapshot())
        assertTrue(feedback.submitting)
        assertFalse(confirmation.dismiss(feedback))
        assertTrue(confirmation.dismissOwnedFeedback(feedback))
        assertNull(confirmation.snapshot())
        assertFalse(f.owner.submit(AccountOperation.Logout) { OTHER })
        assertTrue(f.owner.snapshot().dashboard.cleanupPending)
        assertTrue(f.owner.retryDashboardCleanup(ACCOUNT, f.epoch))
        f.await { f.owner.snapshot().dashboard.operation == null }
        assertEquals(0, actions.get())
    }

    private class Fixture : AutoCloseable {
        val accountThread = AtomicReference<Thread>()
        val preparationThread = AtomicReference<Thread>()
        val gates = CopyOnWriteArrayList<CountDownLatch>()
        val owner = AccountOperationOwner(
            bootstrap = { accountThread.set(Thread.currentThread()); ACCOUNT },
            signedOut = Identity(false), dispatch = { it() },
        )
        val token = Any()
        val epoch: Long
        init {
            check(owner.reconcile())
            await { owner.snapshot().identity == ACCOUNT && owner.snapshot().operation == null }
            epoch = owner.snapshot().accountGeneration
            owner.attachDashboardUi(token, ACCOUNT, epoch)
        }
        fun gate() = CountDownLatch(1).also { gates += it }
        fun await(predicate: () -> Boolean) {
            val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5)
            while (!predicate()) {
                check(System.nanoTime() < deadline) { "Prepared removal did not reach expected state" }
                Thread.sleep(1)
            }
        }
        override fun close() {
            gates.forEach { it.countDown() }
            await { !owner.snapshot().dashboard.cleanupRunning }
            if (owner.snapshot().dashboard.canRetryCleanup) {
                check(owner.retryDashboardCleanup(ACCOUNT, epoch))
                await { !owner.snapshot().dashboard.cleanupRunning }
            }
            owner.close()
            listOfNotNull(accountThread.get(), preparationThread.get()).distinct().forEach {
                it.join(TimeUnit.SECONDS.toMillis(5))
                check(!it.isAlive) { "Owned worker did not finish" }
            }
        }
    }
    private fun fixture(block: (Fixture) -> Unit) {
        val f = Fixture()
        try { block(f) } finally { f.close() }
    }
    companion object {
        private val PROVIDER = "c".repeat(64)
        private val ACCOUNT = Identity(true, "a".repeat(64))
        private val OTHER = Identity(true, "b".repeat(64))
        private fun expectFailure(action: () -> Unit) {
            var failed = false
            try { action() } catch (_: IllegalStateException) { failed = true }
            assertTrue("Expected owner admission rejection", failed)
        }
    }
}
