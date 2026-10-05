package com.smallthingz.centeralssh

import org.junit.Assert.*
import org.junit.Test
import java.net.InetAddress
import java.net.ServerSocket
import java.net.Socket
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicReference

class TerminalTransportTest {
    @Test
    fun rapidInputStaysOrderedAndRemoteEofEndsTheSession() {
        val listener = ServerSocket(0, 1, InetAddress.getLoopbackAddress())
        val bytes = AtomicReference<ByteArray>()
        val serverFailure = AtomicReference<Throwable>()
        val server = Thread {
            try {
                listener.accept().use { socket ->
                    socket.soTimeout = 3_000
                    val result = ByteArray(1024)
                    val input = socket.getInputStream()
                    var offset = 0
                    while (offset < result.size) {
                        val count = input.read(result, offset, result.size - offset)
                        check(count > 0) { "Unexpected input EOF" }
                        offset += count
                    }
                    bytes.set(result)
                }
            } catch (error: Throwable) { serverFailure.set(error) }
        }
        val ended = CountDownLatch(1)
        val failure = AtomicReference<Throwable>()
        val transport = TerminalTransport("127.0.0.1", listener.localPort, {}, { failure.set(it); ended.countDown() })
        try {
            server.start()
            transport.connect()
            repeat(64) { index -> transport.send(ByteArray(16) { index.toByte() }) }
            assertTrue(ended.await(4, TimeUnit.SECONDS))
            server.join(4_000)
            assertFalse(server.isAlive)
            serverFailure.get()?.let { throw AssertionError(it) }
            assertNull(failure.get())
            assertArrayEquals(ByteArray(1024) { (it / 16).toByte() }, bytes.get())
        } finally {
            transport.close()
            listener.close()
            server.join(4_000)
        }
    }

    @Test
    fun localCloseReleasesTheSocketWithoutAnErrorCallback() {
        val listener = ServerSocket(0, 1, InetAddress.getLoopbackAddress())
        listener.soTimeout = 3_000
        var callbacks = 0
        val transport = TerminalTransport("127.0.0.1", listener.localPort, {}, { callbacks++ })
        var accepted: Socket? = null
        try {
            transport.connect()
            accepted = listener.accept()
            accepted.soTimeout = 3_000
            transport.close()
            assertEquals(-1, accepted.getInputStream().read())
            assertEquals(0, callbacks)
            transport.connect()
            transport.send(byteArrayOf(1))
            assertEquals(0, callbacks)
        } finally { transport.close(); accepted?.close(); listener.close() }
    }
}
