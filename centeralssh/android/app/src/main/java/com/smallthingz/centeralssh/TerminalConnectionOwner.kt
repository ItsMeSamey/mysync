package com.smallthingz.centeralssh

import java.util.concurrent.Executors
import java.util.concurrent.ExecutorService

/** Owns a returned forward even when its initiating screen disappears mid-request. */
internal class TerminalConnectionOwner(
    private val open: (HostRecord) -> LocalForward,
    private val release: (String) -> Unit,
    private val dispatch: (() -> Unit) -> Unit,
    private val releaseFailure: (Throwable) -> Unit,
    private val worker: ExecutorService = Executors.newSingleThreadExecutor(),
) : AutoCloseable {
    private val lock = Any()
    private var generation = 0L
    private var closed = false
    private var connecting = false
    private var forward: LocalForward? = null

    fun connect(host: HostRecord, completed: (Result<LocalForward>) -> Unit): Boolean = synchronized(lock) {
        if (closed || connecting || forward != null) return@synchronized false
        connecting = true
        val attempt = ++generation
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
            if (!accepted) result.getOrNull()?.let { closeForward(it) }
            else dispatch {
                val current = synchronized(lock) { !closed && generation == attempt }
                if (current) completed(result)
            }
        }
        true
    }

    fun disconnect() = synchronized(lock) {
        if (closed) return@synchronized
        generation++
        connecting = false
        forward?.let { connection -> worker.execute { closeForward(connection) } }
        forward = null
    }

    override fun close() = synchronized(lock) {
        if (closed) return@synchronized
        disconnect()
        closed = true
        worker.shutdown()
    }

    private fun closeForward(connection: LocalForward) {
        runCatching { release(connection.id) }.onFailure(releaseFailure)
    }
}
