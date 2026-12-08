package com.smallthingz.centeral

import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.async
import kotlinx.coroutines.cancel
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.runBlocking
import org.junit.Assert.*
import org.junit.Test

class LocalSharingReviewReadTest {
    @Test fun failedReadAlwaysHasVisibleTextWithoutChangingProviderDetail() = runBlocking {
        val failure = IllegalStateException()
        val result = readSharingDetailsIfOpen({ true }) { throw failure }
        assertSame(failure, result?.exceptionOrNull())
        for (detail in listOf(result?.exceptionOrNull()?.message, "", " \n\t", 0, Any())) {
            assertEquals("The group review failed.", sharingReadFailureMessage(detail))
        }
        val detail = " Revision changed. Open the review again. "
        assertEquals(detail, sharingReadFailureMessage(detail))
    }

    @Test fun acceptedExitBeforeDispatchSkipsRead() = runBlocking {
        var reads = 0
        assertNull(readSharingDetailsIfOpen({ false }) { ++reads })
        assertEquals(0, reads)
    }

    @Test fun acceptedExitDuringReadDiscardsSuccessAndFailure() = runBlocking {
        for (fail in listOf(false, true)) {
            var open = true
            val finish = CompletableDeferred<Unit>()
            var completed = false
            val read = async(start = CoroutineStart.UNDISPATCHED) {
                readSharingDetailsIfOpen({ open }) {
                    finish.await()
                    completed = true
                    if (fail) error("Late read failure")
                    "Late review"
                }
            }
            open = false
            finish.complete(Unit)
            assertNull(read.await())
            assertTrue(completed)
        }
    }

    @Test fun openReviewReturnsTheOriginalValueOrError() = runBlocking {
        val approval = Any()
        val failure = IllegalArgumentException("Read failed")
        assertSame(approval, readSharingDetailsIfOpen({ true }) { approval }?.getOrThrow())
        assertSame(failure, readSharingDetailsIfOpen({ true }) { throw failure }?.exceptionOrNull())
    }

    @Test fun canceledReaderCannotDeliverEvenIfSheetIsStillOpen() = runBlocking {
        var delivered = false
        val read = async(start = CoroutineStart.UNDISPATCHED) {
            readSharingDetailsIfOpen({ true }) {
                currentCoroutineContext().cancel()
                "Late review"
            }
            delivered = true
        }
        read.join()
        assertTrue(read.isCancelled)
        assertFalse(delivered)
    }

    @Test fun cancellationFromReadIsNeverAnErrorForDisplay() = runBlocking {
        val cause = CancellationException("Reader retired")
        try {
            readSharingDetailsIfOpen({ true }) { throw cause }
            fail("Read cancellation was consumed")
        } catch (canceled: CancellationException) {
            assertSame(cause, canceled)
        }
    }
}
