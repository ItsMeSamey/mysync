package com.smallthingz.centeralssh

import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit

/** Holds at most one output chunk until xterm confirms that it finished consuming it. */
internal class TerminalOutputGate : AutoCloseable {
    private val lock = Any()
    private var pending: Pair<Long, CountDownLatch>? = null
    private var sequence = 0L
    private var closed = false

    fun deliver(bytes: ByteArray, publish: (ByteArray, Long) -> Unit) {
        val consumed = CountDownLatch(1)
        val id = synchronized(lock) {
            if (closed) return
            check(pending == null) { "Terminal output already has an owner" }
            (++sequence).also { pending = it to consumed }
        }
        try {
            publish(bytes, id)
            check(consumed.await(30, TimeUnit.SECONDS)) { "The terminal stopped consuming output" }
        } finally {
            synchronized(lock) { if (pending?.first == id) pending = null }
        }
    }

    fun consumed(id: Long) = synchronized(lock) {
        pending?.takeIf { it.first == id }?.second?.countDown()
    }

    override fun close() = synchronized(lock) {
        closed = true
        pending?.second?.countDown()
        pending = null
    }
}
