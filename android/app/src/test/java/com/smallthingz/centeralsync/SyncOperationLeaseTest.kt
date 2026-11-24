package com.smallthingz.centeralsync

import java.io.IOException
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.async
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeout
import org.junit.Assert.*
import org.junit.Test

/** An ownership model, not evidence of Android kernel or cross-UID behavior. */
class SyncOperationLeaseTest {
    private class Namespace {
        var owner: Socket? = null
        val sockets = mutableListOf<Socket>()
        var maximumOwners = 0
        fun socket(): Socket = synchronized(this) { Socket(this).also { sockets += it } }
    }

    private class Socket(private val namespace: Namespace) : SyncLeaseSocket {
        var closed = false
        var bindFailure: Throwable? = null
        var closeFailure: Throwable? = null
        override fun bind() = synchronized(namespace) {
            bindFailure?.let { throw it }
            if (namespace.owner != null) throw IOException("Address already in use")
            namespace.owner = this
            namespace.maximumOwners = maxOf(namespace.maximumOwners, 1)
        }
        override fun close() = synchronized(namespace) {
            closeFailure?.let { throw it }
            closed = true
            if (namespace.owner === this) namespace.owner = null
        }
    }

    @Test fun independentOwnerCannotEnterUntilFirstOperationAndCleanupFinish() = runBlocking {
        withTimeout(3_000) {
            val namespace = Namespace()
            val first = SyncOperationLeaseFactory(namespace::socket)
            val second = SyncOperationLeaseFactory(namespace::socket)
            val entered = CompletableDeferred<Unit>()
            val release = CompletableDeferred<Unit>()
            var secondCalls = 0
            var firstFinished = false
            val worker = async(Dispatchers.Default) {
                withSyncOperationOwnership(first::acquire, {
                    assertNotNull(namespace.owner)
                    firstFinished = true
                }) {
                    entered.complete(Unit)
                    release.await()
                    7
                }
            }
            entered.await()
            val blocked = runCatching {
                withSyncOperationOwnership(second::acquire, {}) { secondCalls++; 8 }
            }.exceptionOrNull()
            assertTrue(blocked is IOException)
            assertEquals(0, secondCalls)
            assertFalse(firstFinished)
            release.complete(Unit)
            assertEquals(7, worker.await())
            assertTrue(firstFinished)
            assertEquals(8, withSyncOperationOwnership(second::acquire, {}) { secondCalls++; 8 })
            assertEquals(1, secondCalls)
            assertEquals(1, namespace.maximumOwners)
            assertNull(namespace.owner)
            assertTrue(namespace.sockets.all { it.closed })
        }
    }

    @Test fun cancellationKeepsLeaseWhileOwnedCancellationCleanupIsRunning() = runBlocking {
        withTimeout(3_000) {
            val namespace = Namespace()
            val first = SyncOperationLeaseFactory(namespace::socket)
            val second = SyncOperationLeaseFactory(namespace::socket)
            val entered = CompletableDeferred<Unit>()
            val cleanupStarted = CompletableDeferred<Unit>()
            val finishCleanup = CompletableDeferred<Unit>()
            var sessionFinished = false
            val worker = launch(Dispatchers.Default) {
                withSyncOperationOwnership(first::acquire, {
                    assertNotNull(namespace.owner)
                    sessionFinished = true
                }) {
                    try {
                        entered.complete(Unit)
                        awaitCancellation()
                    } finally {
                        withContext(NonCancellable) {
                            cleanupStarted.complete(Unit)
                            finishCleanup.await()
                        }
                    }
                }
            }
            try {
                entered.await()
                worker.cancel()
                cleanupStarted.await()
                assertFalse(sessionFinished)
                assertTrue(runCatching { second.acquire() }.exceptionOrNull() is IOException)
                assertNotNull(namespace.owner)
            } finally {
                finishCleanup.complete(Unit)
                withContext(NonCancellable) { worker.cancelAndJoin() }
            }
            assertTrue(sessionFinished)
            second.acquire().close()
            assertNull(namespace.owner)
            assertTrue(namespace.sockets.all { it.closed })
        }
    }

    @Test fun ordinaryFailureClosesOnlyAfterSessionCleanupAndPreservesPrimary() {
        val namespace = Namespace()
        val factory = SyncOperationLeaseFactory(namespace::socket)
        val primary = IOException("Transfer failed")
        var finished = false
        val failure = runCatching {
            runBlocking {
                withSyncOperationOwnership(factory::acquire, {
                    assertNotNull(namespace.owner)
                    finished = true
                }) { throw primary }
            }
        }.exceptionOrNull()
        assertSame(primary, failure)
        assertTrue(finished)
        assertNull(namespace.owner)
        assertTrue(namespace.sockets.single().closed)
    }

    @Test fun sessionCleanupFailureStillClosesLeaseAndCannotReportSuccess() {
        val namespace = Namespace()
        val factory = SyncOperationLeaseFactory(namespace::socket)
        val primary = IOException("Cannot close retry database")
        val failure = runCatching {
            runBlocking { withSyncOperationOwnership(factory::acquire, { throw primary }) { 7 } }
        }.exceptionOrNull()
        assertSame(primary, failure)
        assertNull(namespace.owner)
        assertTrue(namespace.sockets.single().closed)
    }

    @Test fun failedBindClosesRejectedDescriptorWithoutClosingCurrentOwner() {
        val namespace = Namespace()
        val first = SyncOperationLeaseFactory(namespace::socket)
        val second = SyncOperationLeaseFactory(namespace::socket)
        val held = first.acquire()
        val owner = namespace.owner
        assertThrows(IOException::class.java) { second.acquire() }
        assertSame(owner, namespace.owner)
        assertFalse(namespace.sockets.first().closed)
        assertTrue(namespace.sockets.last().closed)
        held.close()
        second.acquire().close()
        assertNull(namespace.owner)
        assertTrue(namespace.sockets.all { it.closed })
    }

    @Test fun uncertainSuccessfulOwnerCloseBlocksFurtherAcquisitionInSameFactory() {
        val namespace = Namespace()
        val socket = namespace.socket()
        val factory = SyncOperationLeaseFactory { socket }
        val lease = factory.acquire()
        val closeFailure = IOException("Close outcome unknown")
        socket.closeFailure = closeFailure
        val failure = assertThrows(IOException::class.java) { lease.close() }
        assertSame(closeFailure, failure.cause)
        assertThrows(IllegalStateException::class.java) { factory.acquire() }
        assertSame(socket, namespace.owner)
        assertFalse(socket.closed)
        // Only the fixture disposes its intentionally retained fake handle.
        socket.closeFailure = null
        socket.close()
    }

    @Test fun failedBindWithFailedClosePreservesBothErrorsAndPoisonsFactory() {
        val namespace = Namespace()
        val socket = namespace.socket()
        val bindFailure = IOException("Bind failed")
        val closeFailure = IOException("Close failed")
        socket.bindFailure = bindFailure
        socket.closeFailure = closeFailure
        var creates = 0
        val factory = SyncOperationLeaseFactory { creates++; socket }
        val failure = assertThrows(IOException::class.java) { factory.acquire() }
        assertSame(bindFailure, failure.cause)
        assertEquals(listOf(closeFailure), bindFailure.suppressed.toList())
        assertThrows(IllegalStateException::class.java) { factory.acquire() }
        assertEquals(1, creates)
        assertFalse(socket.closed)
        socket.closeFailure = null
        socket.close()
    }

    @Test fun primaryFailureKeepsSessionAndLeaseCleanupFailuresSuppressed() {
        val namespace = Namespace()
        val socket = namespace.socket()
        val factory = SyncOperationLeaseFactory { socket }
        val primary = IOException("Transfer failed")
        val sessionFailure = IOException("Session close failed")
        socket.closeFailure = IOException("Socket close failed")
        val failure = runCatching {
            runBlocking {
                withSyncOperationOwnership(factory::acquire, { throw sessionFailure }) { throw primary }
            }
        }.exceptionOrNull()
        assertSame(primary, failure)
        assertEquals(listOf(sessionFailure), primary.suppressed.toList())
        assertEquals(1, sessionFailure.suppressed.size)
        assertSame(socket.closeFailure, sessionFailure.suppressed.single().cause)
        assertThrows(IllegalStateException::class.java) { factory.acquire() }
        socket.closeFailure = null
        socket.close()
    }

    @Test fun failedAcquireStillFinishesOwnedSessionWithoutStartingWork() {
        val primary = IOException("Unavailable")
        var finished = false
        var ran = false
        val failure = runCatching {
            runBlocking {
                withSyncOperationOwnership<Int>({ throw primary }, { finished = true }) { ran = true; 7 }
            }
        }.exceptionOrNull()
        assertSame(primary, failure)
        assertTrue(finished)
        assertFalse(ran)
    }

    @Test fun localOnlyOperationDoesNotRequireASocket() {
        var finished = false
        assertEquals(7, runBlocking { withSyncOperationOwnership(null, { finished = true }) { 7 } })
        assertTrue(finished)
    }
}
