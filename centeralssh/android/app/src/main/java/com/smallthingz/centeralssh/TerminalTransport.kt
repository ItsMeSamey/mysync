package com.smallthingz.centeralssh

import java.net.InetSocketAddress
import java.net.Socket
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.ThreadPoolExecutor
import java.util.concurrent.TimeUnit

/** One reader and one ordered, bounded writer own the socket for its entire lifetime. */
internal class TerminalTransport(
    private val host: String,
    private val port: Int,
    private val received: (ByteArray) -> Unit,
    private val ended: (Throwable?) -> Unit,
) : AutoCloseable {
    private val lock = Any()
    private val reader = Executors.newSingleThreadExecutor()
    private val writer = ThreadPoolExecutor(1, 1, 0, TimeUnit.MILLISECONDS, ArrayBlockingQueue(128))
    private val ready = CountDownLatch(1)
    private var socket: Socket? = null
    private var closed = false
    private var started = false
    private var queuedBytes = 0

    fun connect() = synchronized(lock) {
        if (closed || started) return@synchronized
        started = true
        val connection = Socket()
        socket = connection
        reader.execute {
            var failure: Throwable? = null
            try {
                connection.connect(InetSocketAddress(host, port), 15_000)
                connection.tcpNoDelay = true
                ready.countDown()
                val input = connection.getInputStream()
                val buffer = ByteArray(16 * 1024)
                while (true) {
                    val count = input.read(buffer)
                    if (count < 0) break
                    if (count > 0) received(buffer.copyOf(count))
                }
            } catch (error: Exception) {
                failure = error
            } finally {
                ready.countDown()
                finish(failure, notify = true)
            }
        }
    }

    fun send(bytes: ByteArray) {
        if (bytes.size > 1024 * 1024) {
            finish(IllegalArgumentException("Terminal input is too large"), notify = true)
            return
        }
        synchronized(lock) {
            if (closed) return
            if (queuedBytes > 1024 * 1024 - bytes.size) {
                finish(IllegalStateException("Terminal input queue is full"), notify = true)
                return
            }
            queuedBytes += bytes.size
            try {
                writer.execute {
                    try {
                        check(ready.await(16, TimeUnit.SECONDS)) { "Terminal connection timed out" }
                        val connection = synchronized(lock) { if (closed) null else socket } ?: return@execute
                        connection.getOutputStream().apply { write(bytes); flush() }
                    } catch (error: Exception) {
                        finish(error, notify = true)
                    } finally {
                        synchronized(lock) { queuedBytes -= bytes.size }
                    }
                }
            } catch (error: RejectedExecutionException) {
                queuedBytes -= bytes.size
                finish(IllegalStateException("Terminal input queue is full", error), notify = true)
            }
        }
    }

    override fun close() { finish(null, notify = false) }

    private fun finish(error: Throwable?, notify: Boolean) {
        val connection = synchronized(lock) {
            if (closed) return
            closed = true
            socket.also { socket = null }
        }
        var failure = error
        try { connection?.close() } catch (close: Exception) {
            if (failure == null) failure = close else failure.addSuppressed(close)
        }
        ready.countDown()
        reader.shutdown()
        writer.shutdownNow()
        if (notify) ended(failure)
    }
}
