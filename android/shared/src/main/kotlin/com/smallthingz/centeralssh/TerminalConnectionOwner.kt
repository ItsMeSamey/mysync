package com.smallthingz.centeralssh

import java.util.concurrent.Executors
import java.util.concurrent.ExecutorService

/** Owns a returned forward even when its initiating screen disappears mid-request. */
internal class TerminalConnectionOwner(
    private val open: (HostRecord) -> LocalForward,
    private val release: (LocalForward) -> Unit,
    private val dispatch: (() -> Unit) -> Unit,
    private val releaseFailure: (Throwable) -> Unit,
    private val worker: ExecutorService = Executors.newSingleThreadExecutor(),
) : AutoCloseable {
    private val lock = Any()
    private var generation = 0L
    // Closing keeps this identity; only a newly accepted connection replaces it.
    private var latestConnectionAttempt = 0L
    private var closed = false
    private var connecting = false
    private var forward: LocalForward? = null

    fun connect(host: HostRecord, completed: (Result<LocalForward>) -> Unit): Boolean = synchronized(lock) {
        if (closed || connecting || forward != null) return@synchronized false
        connecting = true
        val attempt = ++generation
        latestConnectionAttempt = attempt
        worker.execute {
            if (!synchronized(lock) { !closed && generation == attempt }) return@execute
            val result = runCatching { open(host) }
            val accepted = synchronized(lock) {
                if (closed || generation != attempt) false
                else {
                    connecting = false
                    forward = result.getOrNull()
                    true
                }
            }
            if (!accepted) result.getOrNull()?.let { closeForward(it, attempt) }
            else dispatch {
                val current = synchronized(lock) { !closed && generation == attempt }
                if (current) completed(result)
            }
        }
        true
    }

    /** A queued callback from an old pane must not disconnect a newer forward. */
    fun disconnectIfCurrent(forwardId: String): Boolean = synchronized(lock) {
        if (closed || forward?.id != forwardId) return@synchronized false
        disconnect()
        true
    }

    fun disconnect() = synchronized(lock) {
        if (closed) return@synchronized
        generation++
        connecting = false
        val attempt = latestConnectionAttempt
        forward?.let { connection -> worker.execute { closeForward(connection, attempt) } }
        forward = null
    }

    override fun close() = synchronized(lock) {
        if (closed) return@synchronized
        disconnect()
        closed = true
        worker.shutdown()
    }

    private fun closeForward(connection: LocalForward, attempt: Long) {
        runCatching { release(connection) }.onFailure { failure ->
            dispatch {
                // Check at UI delivery, after any newer Connect accepted while release blocked.
                val current = synchronized(lock) { !closed && latestConnectionAttempt == attempt }
                if (current) releaseFailure(failure)
            }
        }
    }
}
