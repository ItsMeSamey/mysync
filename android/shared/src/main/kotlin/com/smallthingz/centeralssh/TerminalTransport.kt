package com.smallthingz.centeralssh

import java.io.EOFException
import java.io.IOException
import java.io.InputStream
import java.io.OutputStream
import java.net.InetSocketAddress
import java.net.Socket
import java.net.SocketTimeoutException
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.ScheduledFuture
import java.util.concurrent.ThreadPoolExecutor
import java.util.concurrent.TimeUnit

internal enum class TerminalTransportStage { CONNECT, NEGOTIATE, STREAM }

internal class TerminalTransportFailure(
    val stage: TerminalTransportStage,
    cause: Exception,
) : IOException(
    (when (stage) {
        TerminalTransportStage.CONNECT -> "Could not connect to the terminal data stream."
        TerminalTransportStage.NEGOTIATE -> "Could not negotiate the remote terminal."
        TerminalTransportStage.STREAM -> "The terminal data stream was interrupted."
    }) + " ${cause.message ?: cause.javaClass.simpleName}",
    cause,
)

internal class TerminalProcessExit(val code: Int) : IOException("Remote terminal exited with status $code.")

/** One reader and one ordered, bounded writer own the socket for its entire lifetime. */
internal class TerminalTransport(
    private val host: String,
    private val port: Int,
    private val received: (ByteArray) -> Unit,
    private val ended: (Throwable?) -> Unit,
    private val connected: () -> Unit = {},
    private val protocol: TerminalProtocol = TerminalProtocol.LEGACY,
    private val negotiationTimeoutMillis: Long = 15_000,
) : AutoCloseable {
    init { require(negotiationTimeoutMillis in 1..15_000) }

    private val lock = Any()
    private val reader = Executors.newSingleThreadExecutor()
    private val writer = ThreadPoolExecutor(1, 1, 0, TimeUnit.MILLISECONDS, ArrayBlockingQueue(128))
    private val negotiationTimer = if (protocol == TerminalProtocol.PTY_V1)
        Executors.newSingleThreadScheduledExecutor() else null
    private var negotiationTask: ScheduledFuture<*>? = null
    private val ready = CountDownLatch(1)
    private var socket: Socket? = null
    private var closed = false
    private var started = false
    private var established = false
    private var inputEnded = false
    private var queuedBytes = 0

    fun connect(initialSize: TerminalSize = TerminalSize(80, 24)) = synchronized(lock) {
        if (closed || started) return@synchronized
        started = true
        val connection = Socket()
        socket = connection
        val deadline = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(negotiationTimeoutMillis)
        negotiationTask = negotiationTimer?.schedule({
            finish(TerminalTransportFailure(TerminalTransportStage.NEGOTIATE,
                SocketTimeoutException("Terminal negotiation timed out")), notify = true,
                onlyWhileNegotiating = true)
        }, negotiationTimeoutMillis, TimeUnit.MILLISECONDS)
        reader.execute {
            var failure: Throwable? = null
            try {
                connection.connect(InetSocketAddress(host, port),
                    if (protocol == TerminalProtocol.PTY_V1) remainingMillis(deadline) else 15_000)
                connection.tcpNoDelay = true
                val input = connection.getInputStream()
                if (protocol == TerminalProtocol.PTY_V1) {
                    // Hello cannot queue behind input tasks that are themselves waiting for Ready.
                    connection.getOutputStream().apply {
                        write(TerminalStreamCodec.encodeHello(initialSize))
                        flush()
                    }
                    val response = TerminalStreamCodec.readServer(input) {
                        connection.soTimeout = remainingMillis(deadline)
                    }
                    when (response) {
                        is TerminalServerFrame.Ready -> if (response.size != initialSize)
                            throw IOException("The terminal confirmed different initial dimensions")
                        is TerminalServerFrame.Error -> throw IOException("Remote terminal: ${response.message}")
                        null -> throw EOFException("The terminal closed before negotiation completed")
                        else -> throw IOException("The terminal stream did not begin with Ready")
                    }
                    connection.soTimeout = 0
                }
                synchronized(lock) {
                    if (closed) return@execute
                    if (protocol == TerminalProtocol.PTY_V1) remainingMillis(deadline)
                    established = true
                    stopNegotiationTimer()
                    // Post establishment before a writer or EOF can publish closure.
                    // This callback must stay nonblocking; the bridge only posts to main.
                    connected()
                    if (closed) return@execute
                    ready.countDown()
                }
                if (protocol == TerminalProtocol.PTY_V1) readPty(input) else readLegacy(input)
            } catch (error: Exception) {
                failure = if (error is TerminalProcessExit) error else connectionFailure(connection, error)
            } finally {
                finish(failure, notify = true)
            }
        }
    }

    fun isConnected(): Boolean = synchronized(lock) { !closed && established && socket?.isConnected == true }

    /** True means queued locally; it does not confirm remote execution. Bytes are unchanged. */
    fun send(bytes: ByteArray): Boolean = enqueue(bytes, endInput = false)

    /** Legacy write EOF; for PTY this is one reusable canonical EOF-key event. */
    fun endInput(bytes: ByteArray = byteArrayOf()): Boolean = enqueue(bytes, endInput = true)

    fun resize(size: TerminalSize): Boolean =
        protocol == TerminalProtocol.PTY_V1 && enqueue(byteArrayOf(), endInput = false, size = size)

    private fun enqueue(bytes: ByteArray, endInput: Boolean, size: TerminalSize? = null): Boolean {
        synchronized(lock) {
            if (closed || inputEnded) return false
            if (bytes.size > MAX_QUEUED_BYTES) {
                finish(IllegalArgumentException("Terminal input is too large"), notify = true)
                return false
            }
            if (queuedBytes > MAX_QUEUED_BYTES - bytes.size) {
                finish(IllegalStateException("Terminal input queue is full"), notify = true)
                return false
            }
            queuedBytes += bytes.size
            try {
                writer.execute {
                    var connection: Socket? = null
                    try {
                        check(ready.await(16, TimeUnit.SECONDS)) { "Terminal connection timed out" }
                        val active = synchronized(lock) { if (closed) null else socket } ?: return@execute
                        connection = active
                        active.getOutputStream().apply {
                            if (protocol == TerminalProtocol.PTY_V1) {
                                writePtyInput(this, bytes)
                                if (size != null) write(TerminalStreamCodec.encodeResize(size))
                                if (endInput) write(TerminalStreamCodec.encodeEndInput())
                            } else write(bytes)
                            flush()
                        }
                        if (endInput && protocol == TerminalProtocol.LEGACY) active.shutdownOutput()
                    } catch (error: Exception) {
                        finish(connectionFailure(connection, error), notify = true)
                    } finally {
                        synchronized(lock) { queuedBytes -= bytes.size }
                    }
                }
                // PTY EOF is a key event, so later input and window-size events remain valid.
                if (endInput && protocol == TerminalProtocol.LEGACY) inputEnded = true
                return true
            } catch (error: RejectedExecutionException) {
                queuedBytes -= bytes.size
                finish(IllegalStateException("Terminal input queue is full", error), notify = true)
                return false
            }
        }
    }

    private fun writePtyInput(output: OutputStream, bytes: ByteArray) {
        var offset = 0
        while (offset < bytes.size) {
            val end = minOf(bytes.size, offset + TerminalStreamCodec.MAX_DATA_BYTES)
            output.write(TerminalStreamCodec.encodeInput(bytes.copyOfRange(offset, end)))
            offset = end
        }
    }

    private fun readLegacy(input: InputStream) {
        val buffer = ByteArray(16 * 1024)
        while (true) {
            val count = input.read(buffer)
            if (count < 0) return
            if (count > 0) received(buffer.copyOf(count))
        }
    }

    private fun readPty(input: InputStream) {
        while (true) {
            when (val frame = TerminalStreamCodec.readServer(input)) {
                is TerminalServerFrame.Output -> received(frame.bytes)
                is TerminalServerFrame.Exited -> {
                    if (frame.code != null && frame.code != 0) throw TerminalProcessExit(frame.code)
                    return
                }
                is TerminalServerFrame.Error -> throw IOException("Remote terminal: ${frame.message}")
                is TerminalServerFrame.Ready -> throw IOException("Terminal negotiation repeated within a session")
                null -> throw EOFException("The terminal closed without an exit status")
            }
        }
    }

    override fun close() { finish(null, notify = false) }

    private fun remainingMillis(deadline: Long): Int {
        val remaining = deadline - System.nanoTime()
        if (remaining <= 0) throw SocketTimeoutException("Terminal negotiation timed out")
        return TimeUnit.NANOSECONDS.toMillis(remaining).coerceIn(1, 15_000).toInt()
    }

    private fun connectionFailure(connection: Socket?, cause: Exception): TerminalTransportFailure =
        TerminalTransportFailure(
            when {
                connection?.isConnected != true -> TerminalTransportStage.CONNECT
                protocol == TerminalProtocol.PTY_V1 && !synchronized(lock) { established } ->
                    TerminalTransportStage.NEGOTIATE
                else -> TerminalTransportStage.STREAM
            }, cause,
        )

    private fun stopNegotiationTimer() {
        negotiationTask?.cancel(false)
        negotiationTimer?.shutdownNow()
    }

    private fun finish(error: Throwable?, notify: Boolean, onlyWhileNegotiating: Boolean = false) {
        val connection = synchronized(lock) {
            // Cancellation alone cannot stop a deadline task that already began running.
            if (closed || (onlyWhileNegotiating && established)) return
            closed = true
            socket.also { socket = null }
        }
        stopNegotiationTimer()
        var failure = error
        try { connection?.close() } catch (close: Exception) {
            if (failure == null) failure = close else failure.addSuppressed(close)
        }
        ready.countDown()
        // A writer failure may close the socket while received() still owns an output chunk.
        // Queue completion behind that read task so its bytes reach the view before closure.
        if (notify) reader.execute { ended(failure) }
        reader.shutdown()
        writer.shutdownNow()
    }

    private companion object { const val MAX_QUEUED_BYTES = 1024 * 1024 }
}
