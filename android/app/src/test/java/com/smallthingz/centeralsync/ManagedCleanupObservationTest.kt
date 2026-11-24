package com.smallthingz.centeralsync

import java.io.Closeable
import java.io.IOException
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.async
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext
import org.junit.Assert.*
import org.junit.Test

class ManagedCleanupObservationTest {
    private fun completedRun() = ManagedFolderRunCompletion(
        ManagedFolderRunBundle("owned.sync", "1".repeat(32), "a".repeat(64), "b".repeat(64), "c".repeat(64)),
        SyncMode.SendReceive, "f".repeat(64), 2, 1, 1, 0, 0, 0, 0)

    @Test fun completedLogicalCheckpointMatchesCanonicalBytesAndUtf8Ordering() {
        val bundle = completedRun().bundle
        val first = Entry("d".repeat(64), 2, 3, false, "4".repeat(32), 1)
        val second = Entry("e".repeat(64), 5, 6, false, "7".repeat(32), 2, "object")
        val entries = linkedMapOf("\uD800\uDC00.txt" to second, "\uE000.txt" to first)
        // Independent fixed vector of the Rust v1 byte format. UTF-16 sorts these paths oppositely.
        val checkpoint = managedFolderCheckpoint(bundle, entries)
        assertEquals("4ceb0c5344ddf40676094b3bee0f7e9e4e24c9447d22c7f11fc080f49a07cdac", checkpoint)
        assertEquals(checkpoint, managedFolderCheckpoint(bundle, entries.toList().reversed().toMap()))
        for (changed in listOf(first.copy(hash = "9".repeat(64)), first.copy(size = 3),
            first.copy(modifiedMs = 4), first.copy(deleted = true), first.copy(origin = "8".repeat(32)),
            first.copy(chunks = 2), first.copy(objectKey = ""))) {
            assertNotEquals(checkpoint, managedFolderCheckpoint(bundle, entries + ("\uE000.txt" to changed)))
        }
        assertNotEquals(checkpoint, managedFolderCheckpoint(bundle.copy(filesPublicKey = "e".repeat(64)), entries))
        assertNotEquals(checkpoint, managedFolderCheckpoint(bundle, entries - "\uE000.txt"))
    }

    @Test fun completedObservationWaitsForActualOwnedCloseAndWithholdsFailedOrCancelledRuns() = runBlocking {
        val completed = completedRun()
        for (failClose in listOf(false, true)) {
            val observation = ManagedCleanupObservation()
            val closeFailure = IOException("owned lease close failed")
            var candidate: ManagedFolderRunCompletion? = null
            var closes = 0
            var finishes = 0
            val failure = withContext(observation.context()) {
                try {
                    withSyncOperationOwnership({ Closeable { closes++; if (failClose) throw closeFailure } },
                        { finishes++ }) { candidate = completed }
                    null
                } catch (caught: Throwable) { caught }
            }
            val outcome = finalizedManagedFolderOutcome(failure, observation.failure(), false, true, candidate)
            assertEquals(1, closes)
            assertEquals(1, finishes)
            if (failClose) {
                assertNull(outcome.completed)
                assertSame(closeFailure, outcome.cleanupError)
            } else {
                assertSame(completed, outcome.completed)
                assertNull(outcome.syncError)
                assertNull(outcome.cleanupError)
            }
        }
        for (failure in listOf(IOException("sync failed"), CancellationException("cancelled"))) {
            val outcome = finalizedManagedFolderOutcome(failure, null, false, true, completed)
            assertSame(failure, outcome.syncError)
            assertNull(outcome.cleanupError)
            assertNull(outcome.completed)
        }
        val recovery = finalizedManagedFolderOutcome(null, null, true, true, completed)
        assertNull(recovery.completed)
        assertNull(recovery.syncError)
        assertEquals("Application folder replacement recovery is still pending", recovery.cleanupError?.message)
        assertNull(finalizedManagedFolderOutcome(null, null, false, false, completed).completed)
        // An unavailable optional report does not change the already-successful local result.
        val unreported = finalizedManagedFolderOutcome(null, null, false, true, null)
        assertNull(unreported.syncError)
        assertNull(unreported.cleanupError)
        assertNull(unreported.completed)
        assertNull(ManagedFolderEngineOutcome(null, null).completed)
    }

    // Catch inside the observation context: coroutine stack recovery may copy an
    // exception crossing withContext, while these tests verify exact owned causes.
    @Test fun completedViewsRequireExactBundleAndCurrentReceiptTimesButDiscloseDifferentModes() {
        val view = checkNotNull(NativeCompletedView.from(completedRun()))
        val peer = NativePeerCompletedView("a".repeat(64), "b".repeat(64), "Owned laptop",
            view.copy(mode = SyncMode.ReceiveOnly), 900, 20, 1000)
        val details = NativeCompletedDetails(view, 900, listOf(peer))
        assertEquals(NativeCompletedComparison.Match, nativeCompletedComparisonAt(details, peer, 1200))
        assertEquals(NativeCompletedComparison.Differ,
            nativeCompletedComparisonAt(details, peer.copy(view = view.copy(checkpointHex = "e".repeat(64))), 1200))
        assertEquals(NativeCompletedComparison.Unavailable,
            nativeCompletedComparisonAt(details, peer.copy(view = view.copy(bundle = view.bundle.copy(filesPublicKey = "d".repeat(64)))), 1200))
        for (invalid in listOf(details.copy(local = null), details.copy(localCompletedAtElapsedMs = null),
            details.copy(localCompletedAtElapsedMs = 1201))) {
            assertEquals(NativeCompletedComparison.Unavailable, nativeCompletedComparisonAt(invalid, peer, 1200))
        }
        assertEquals(NativeCompletedComparison.Unavailable, nativeCompletedComparisonAt(details, peer.copy(receivedAtElapsedMs = 1201), 1200))
        assertEquals(NativeCompletedComparison.Unavailable, compareNativeCompletedViews(view.copy(schema = 2), view))
        assertEquals(NativeCompletedComparison.Unavailable, compareNativeCompletedViews(view, null))
    }

    @Test fun operationFailureAndCancellationWithSuccessfulCloseAreNotCleanupDebt() = runBlocking {
        for (problem in listOf(IOException("sync failed"), CancellationException("cancelled"))) {
            val observation = ManagedCleanupObservation()
            var closed = 0
            var finished = 0
            val caught = withContext(observation.context()) {
                try {
                    withSyncOperationOwnership({ Closeable { closed++ } }, { finished++ }) { throw problem }
                    null
                } catch (failure: Throwable) { failure }
            }
            assertSame(problem, caught)
            assertEquals(1, closed)
            assertEquals(1, finished)
            assertNull(observation.failure())
        }
        assertNull(ManagedCleanupObservation.current.get())
    }

    @Test fun actualCloseFailuresPreserveOriginalFailureAndEveryOwnedClosure() = runBlocking {
        val observation = ManagedCleanupObservation()
        val operationFailure = IOException("file conflict")
        val storeFailure = IOException("store close failed")
        val leaseFailure = IOException("lease close failed")
        val order = mutableListOf<String>()
        val caught = withContext(observation.context()) {
            try {
                withSyncOperationOwnership({ Closeable { order += "lease"; throw leaseFailure } },
                    { order += "store"; throw storeFailure }) { order += "work"; throw operationFailure }
                null
            } catch (failure: Throwable) { failure }
        }
        assertSame(operationFailure, caught)
        assertEquals(listOf("work", "store", "lease"), order)
        assertSame(storeFailure, observation.failure())
        assertTrue(operationFailure.suppressed.any { it === storeFailure })
        assertTrue(storeFailure.suppressed.any { it === leaseFailure })
        assertSame(storeFailure, observation.failure())
        assertEquals(1, storeFailure.suppressed.count { it === leaseFailure })
    }

    @Test fun failedLeaseAcquisitionStillReportsItsActualCloseDebtAndKeepsLatch() = runBlocking {
        val observation = ManagedCleanupObservation()
        val bindFailure = IOException("bind failed")
        val closeFailure = IOException("close failed after bind")
        var constructed = 0
        var finishes = 0
        val leases = SyncOperationLeaseFactory {
            constructed++
            object : SyncLeaseSocket {
                override fun bind(): Unit = throw bindFailure
                override fun close(): Unit = throw closeFailure
            }
        }
        val caught = withContext(observation.context()) {
            try {
                withSyncOperationOwnership(leases::acquire, { finishes++ }) { fail("Work must not start after failed bind") }
                null
            } catch (failure: Throwable) { failure }
        }
        assertTrue(caught is IOException)
        assertSame(bindFailure, caught!!.cause)
        assertSame(closeFailure, observation.failure())
        assertEquals(1, finishes)
        assertTrue(bindFailure.suppressed.any { it === closeFailure })
        assertThrows(IllegalStateException::class.java) { leases.acquire() }
        assertEquals(1, constructed)
    }

    @Test fun streamCloseObservationFollowsCoroutineAcrossThreadsWithoutLeakingIntoOtherOwners() = runBlocking {
        val first = ManagedCleanupObservation()
        val second = ManagedCleanupObservation()
        val closeFailure = IOException("document stream close failed")
        val blockFailure = IOException("document read failed")
        val failing = async(Dispatchers.Default + first.context()) {
            try { AutoCloseable { throw closeFailure }.trackedUse { throw blockFailure } }
            catch (failure: Throwable) { assertSame(blockFailure, failure) }
        }
        val ordinary = async(Dispatchers.Default + second.context()) {
            var closed = false
            AutoCloseable { closed = true }.trackedUse { assertFalse(closed) }
            assertTrue(closed)
            assertNull(ManagedCleanupObservation.current.get()?.failure())
        }
        failing.await(); ordinary.await()
        assertSame(closeFailure, first.failure())
        assertTrue(blockFailure.suppressed.any { it === closeFailure })
        assertNull(second.failure())
        assertNull(ManagedCleanupObservation.current.get())
    }
}
