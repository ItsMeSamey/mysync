package org.example.centeral.syncpointreference

import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.cancel
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext
import org.junit.Assert.*
import org.junit.Test

class ReferenceOperationOwnerTest {
    @Test fun recreationCannotAdmitNewWorkWhileCancelledOperationStillCloses() = runBlocking {
        val owner = ReferenceOperationOwner()
        val prior = SupervisorJob()
        val previousActivity = CoroutineScope(prior + Dispatchers.Unconfined)
        val entered = CompletableDeferred<Unit>()
        val release = CompletableDeferred<Unit>()
        var successorRan = false
        assertTrue(owner.start(previousActivity) {
            try { awaitCancellation() }
            finally { withContext(NonCancellable) { entered.complete(Unit); release.await() } }
        })
        previousActivity.cancel()
        try {
            entered.await()
            assertFalse(prior.isCompleted)
            assertFalse(owner.start(this) { successorRan = true })
            assertFalse(successorRan)
        } finally { release.complete(Unit); prior.join() }
        val done = CompletableDeferred<Unit>()
        assertTrue(owner.start(this) { successorRan = true; done.complete(Unit) })
        done.await()
        assertTrue(successorRan)
    }
}
