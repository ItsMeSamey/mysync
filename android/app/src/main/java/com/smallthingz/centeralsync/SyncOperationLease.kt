package com.smallthingz.centeralsync

import android.net.LocalSocket
import android.net.LocalSocketAddress
import java.io.Closeable
import java.io.IOException
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive

// Physical folders are not scoped by account, app UID, or QA/prod namespace.
internal const val SYNC_OPERATION_SOCKET_NAME = "com.smallthingz.centeralsync.operation.v1"

internal interface SyncLeaseSocket : Closeable {
    fun bind()
}

private class AndroidSyncLeaseSocket : SyncLeaseSocket {
    private val socket = LocalSocket(LocalSocket.SOCKET_STREAM)
    override fun bind() = socket.bind(
        LocalSocketAddress(SYNC_OPERATION_SOCKET_NAME, LocalSocketAddress.Namespace.ABSTRACT),
    )
    override fun close() = socket.close()
}

/** A bind owns the kernel name until close or process death; it never expires mid-write. */
internal class SyncOperationLeaseFactory(
    private val createSocket: () -> SyncLeaseSocket = ::AndroidSyncLeaseSocket,
) {
    // Keep uncertain descriptors reachable and reject more work in this process.
    private val uncertainSockets = mutableListOf<SyncLeaseSocket>()

    @Synchronized
    fun acquire(): Closeable {
        check(uncertainSockets.isEmpty()) {
            "Folder sync coordination did not close safely. Restart this app before syncing again."
        }
        val socket = createSocket()
        try {
            socket.bind()
        } catch (failure: Throwable) {
            try {
                socket.close()
            } catch (closeFailure: Throwable) {
                uncertainSockets += socket
                ManagedCleanupObservation.closedWithFailure(closeFailure)
                if (closeFailure !== failure) failure.addSuppressed(closeFailure)
            }
            if (failure is CancellationException || failure is android.os.OperationCanceledException || failure is Error) throw failure
            throw IOException(
                "Folder sync could not acquire its device coordination lock. " +
                    "Another Centeral app may be syncing. Wait for it to finish, then retry. " +
                    "If this continues, restart the apps.",
                failure,
            )
        }
        return object : Closeable {
            private var closed = false
            @Synchronized
            override fun close() {
                if (closed) return
                closed = true
                try {
                    socket.close()
                } catch (failure: Throwable) {
                    synchronized(this@SyncOperationLeaseFactory) { uncertainSockets += socket }
                    throw IOException(
                        "Folder sync coordination could not be released safely. " +
                            "Restart this app before syncing again. Your files and saved folders are kept.",
                        failure,
                    )
                }
            }
        }
    }
}

// Every production repository shares the close-uncertainty latch.
internal val AndroidSyncOperationLeases = SyncOperationLeaseFactory()

/** Owned work and its session cleanup finish before the cross-process owner is released. */
internal suspend fun <T> withSyncOperationOwnership(
    acquire: (() -> Closeable?)?,
    finishOwned: () -> Unit,
    operation: suspend () -> T,
): T {
    var lease: Closeable? = null
    var operationFailure: Throwable? = null
    try {
        lease = acquire?.invoke()
        currentCoroutineContext().ensureActive()
        return operation()
    } catch (failure: Throwable) {
        operationFailure = failure
        throw failure
    } finally {
        var cleanupFailure: Throwable? = null
        try {
            finishOwned()
        } catch (failure: Throwable) {
            cleanupFailure = failure
        }
        try {
            lease?.close()
        } catch (failure: Throwable) {
            val earlier = cleanupFailure
            if (earlier == null) cleanupFailure = failure
            else if (earlier !== failure) earlier.addSuppressed(failure)
        }
        cleanupFailure?.let { failure ->
            ManagedCleanupObservation.closedWithFailure(failure)
            val earlier = operationFailure
            if (earlier == null) throw failure
            else if (earlier !== failure) earlier.addSuppressed(failure)
        }
    }
}
