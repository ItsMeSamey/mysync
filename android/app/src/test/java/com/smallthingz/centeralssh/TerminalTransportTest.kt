package com.smallthingz.centeralssh

import org.junit.Assert.*
import org.junit.Test
import java.io.ByteArrayOutputStream
import java.net.ConnectException
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.ServerSocket
import java.net.Socket
import java.net.SocketException
import java.util.Collections
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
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
        val transport = TerminalTransport(checkNotNull(listener.inetAddress.hostAddress), listener.localPort, {}, { failure.set(it); ended.countDown() })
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
    fun orderedEndInputPreservesRawBytesAndReadsFinalTailBeforeRemoteEof() {
        for (queueBeforeConnect in listOf(false, true)) {
            for (finalBytes in listOf(byteArrayOf(), "final-π\r\u007f\n".toByteArray(Charsets.UTF_8))) {
                val listener = ServerSocket(0, 1, InetAddress.getLoopbackAddress())
                listener.soTimeout = 3_000
                val ended = CountDownLatch(1)
                val ends = AtomicInteger()
                val failure = AtomicReference<Throwable>()
                val received = ByteArrayOutputStream()
                val events = Collections.synchronizedList(mutableListOf<String>())
                val transport = TerminalTransport(
                    checkNotNull(listener.inetAddress.hostAddress), listener.localPort,
                    received = { received.write(it); events.add("received") },
                    ended = { failure.set(it); ends.incrementAndGet(); events.add("ended"); ended.countDown() },
                    connected = { events.add("connected") },
                )
                var accepted: Socket? = null
                try {
                    if (!queueBeforeConnect) {
                        transport.connect()
                        accepted = listener.accept()
                    }
                    val expected = ByteArray(1024) { (it % 256).toByte() }
                    repeat(64) { index ->
                        assertTrue(transport.send(expected.copyOfRange(index * 16, (index + 1) * 16)))
                    }
                    assertTrue(transport.endInput(finalBytes))
                    assertFalse(transport.send("late write".toByteArray()))
                    assertFalse(transport.endInput("duplicate final bytes".toByteArray()))
                    assertFalse(transport.endInput())
                    // Rejected late input, including oversized payloads, must not abort the tail.
                    val oversized = ByteArray(1024 * 1024 + 1)
                    assertFalse(transport.send(oversized))
                    assertFalse(transport.endInput(oversized))
                    if (queueBeforeConnect) {
                        transport.connect()
                        accepted = listener.accept()
                    }
                    val peer = checkNotNull(accepted)
                    peer.soTimeout = 3_000
                    assertArrayEquals(expected + finalBytes, peer.getInputStream().readBytes())
                    // The peer has observed stdin EOF but deliberately keeps its output open.
                    assertTrue(transport.isConnected())
                    assertEquals(1L, ended.count)
                    assertEquals(listOf("connected"), events.toList())
                    assertFalse(transport.send(byteArrayOf(42)))
                    val tail = "RESULT: final output after input EOF\n".toByteArray(Charsets.UTF_8)
                    peer.getOutputStream().apply { write(tail); flush() }
                    peer.shutdownOutput()
                    assertTrue(ended.await(4, TimeUnit.SECONDS))
                    assertNull(failure.get())
                    assertArrayEquals(tail, received.toByteArray())
                    assertEquals("connected", events.first())
                    assertEquals("ended", events.last())
                    assertEquals(1, ends.get())
                    assertFalse(transport.isConnected())
                    transport.close()
                    transport.close()
                    assertFalse(transport.send(byteArrayOf(42)))
                    assertFalse(transport.endInput())
                    assertEquals(1, ends.get())
                } finally {
                    transport.close()
                    accepted?.close()
                    listener.close()
                }
            }
        }
    }

    @Test
    fun localCloseReleasesTheSocketWithoutAnErrorCallback() {
        val listener = ServerSocket(0, 1, InetAddress.getLoopbackAddress())
        listener.soTimeout = 3_000
        var callbacks = 0
        val transport = TerminalTransport(checkNotNull(listener.inetAddress.hostAddress), listener.localPort, {}, { callbacks++ })
        var accepted: Socket? = null
        try {
            transport.connect()
            accepted = listener.accept()
            accepted.soTimeout = 3_000
            transport.close()
            assertEquals(-1, accepted.getInputStream().read())
            assertEquals(0, callbacks)
            transport.connect()
            assertFalse(transport.send(byteArrayOf(1)))
            assertFalse(transport.endInput())
            assertEquals(0, callbacks)
        } finally { transport.close(); accepted?.close(); listener.close() }
    }

    @Test
    fun quietSocketEstablishesWithoutOutputAndRepeatedConnectDoesNothing() {
        val listener = ServerSocket(0, 1, InetAddress.getLoopbackAddress())
        listener.soTimeout = 3_000
        val connected = CountDownLatch(1)
        val ended = CountDownLatch(1)
        val connections = AtomicInteger()
        val received = AtomicInteger()
        val failure = AtomicReference<Throwable>()
        val transport = TerminalTransport(
            checkNotNull(listener.inetAddress.hostAddress), listener.localPort,
            received = { received.incrementAndGet() },
            ended = { failure.set(it); ended.countDown() },
            connected = { connections.incrementAndGet(); connected.countDown() },
        )
        var accepted: Socket? = null
        try {
            transport.connect()
            accepted = listener.accept()
            assertTrue(connected.await(3, TimeUnit.SECONDS))
            transport.connect()
            assertEquals(1, connections.get())
            assertEquals(0, received.get())
            assertEquals(1L, ended.count)
            accepted.close()
            assertTrue(ended.await(3, TimeUnit.SECONDS))
            assertNull(failure.get())
        } finally {
            transport.close()
            accepted?.close()
            listener.close()
        }
    }

    @Test
    fun immediatePayloadAndEofFollowEstablishmentInOrder() {
        val listener = ServerSocket(0, 1, InetAddress.getLoopbackAddress())
        listener.soTimeout = 3_000
        val events = Collections.synchronizedList(mutableListOf<String>())
        val ended = CountDownLatch(1)
        val failure = AtomicReference<Throwable>()
        val serverFailure = AtomicReference<Throwable>()
        val server = Thread {
            try {
                listener.accept().use { socket ->
                    socket.getOutputStream().apply { write(byteArrayOf(42)); flush() }
                }
            } catch (error: Throwable) {
                serverFailure.set(error)
            }
        }
        val transport = TerminalTransport(
            checkNotNull(listener.inetAddress.hostAddress), listener.localPort,
            received = { assertArrayEquals(byteArrayOf(42), it); events.add("received") },
            ended = { failure.set(it); events.add("ended"); ended.countDown() },
            connected = { events.add("connected") },
        )
        try {
            server.start()
            transport.connect()
            assertTrue(ended.await(4, TimeUnit.SECONDS))
            server.join(4_000)
            assertFalse(server.isAlive)
            serverFailure.get()?.let { throw AssertionError(it) }
            assertNull(failure.get())
            assertEquals(listOf("connected", "received", "ended"), events.toList())
        } finally {
            transport.close()
            listener.close()
            server.join(4_000)
        }
    }

    @Test
    fun refusedSocketReportsFailureWithoutEstablishment() {
        val reservation = Socket()
        reservation.bind(InetSocketAddress(InetAddress.getLoopbackAddress(), 0))
        val connected = AtomicInteger()
        val callbacks = AtomicInteger()
        val ended = CountDownLatch(1)
        val failure = AtomicReference<Throwable>()
        val transport = TerminalTransport(
            checkNotNull(reservation.localAddress.hostAddress), reservation.localPort,
            received = { fail("Refused socket delivered output") },
            ended = { failure.set(it); callbacks.incrementAndGet(); ended.countDown() },
            connected = { connected.incrementAndGet() },
        )
        try {
            assertTrue(transport.endInput("queued before refusal".toByteArray()))
            transport.connect()
            assertTrue(ended.await(4, TimeUnit.SECONDS))
            val reported = failure.get()
            assertTrue(reported is TerminalTransportFailure)
            reported as TerminalTransportFailure
            assertEquals(TerminalTransportStage.CONNECT, reported.stage)
            assertTrue(reported.cause is ConnectException)
            assertTrue(reported.message!!.startsWith("Could not connect to the terminal data stream."))
            assertTrue(reported.message!!.contains(checkNotNull(reported.cause?.message)))
            assertEquals(0, connected.get())
            assertEquals(1, callbacks.get())
            assertFalse(transport.send(byteArrayOf(1)))
            assertFalse(transport.endInput())
        } finally {
            transport.close()
            reservation.close()
        }
    }

    @Test
    fun resetAfterConnectionReportsInterruptedStreamAndOriginalCause() {
        val listener = ServerSocket(0, 1, InetAddress.getLoopbackAddress())
        listener.soTimeout = 3_000
        val connected = CountDownLatch(1)
        val ended = CountDownLatch(1)
        val connections = AtomicInteger()
        val callbacks = AtomicInteger()
        val failure = AtomicReference<Throwable>()
        val transport = TerminalTransport(
            checkNotNull(listener.inetAddress.hostAddress), listener.localPort,
            received = { fail("Reset peer did not send output") },
            ended = { failure.set(it); callbacks.incrementAndGet(); ended.countDown() },
            connected = { connections.incrementAndGet(); connected.countDown() },
        )
        var accepted: Socket? = null
        try {
            transport.connect()
            val peer = listener.accept().also { accepted = it }
            assertTrue(connected.await(3, TimeUnit.SECONDS))
            // Abrupt closure is confined to this test's already accepted peer.
            peer.setSoLinger(true, 0)
            peer.close()
            assertTrue(ended.await(4, TimeUnit.SECONDS))
            val reported = failure.get()
            assertTrue(reported is TerminalTransportFailure)
            reported as TerminalTransportFailure
            assertEquals(TerminalTransportStage.STREAM, reported.stage)
            assertTrue(reported.cause is SocketException)
            assertFalse(reported.cause is ConnectException)
            assertTrue(reported.message!!.startsWith("The terminal data stream was interrupted."))
            assertTrue(reported.message!!.contains(checkNotNull(reported.cause?.message)))
            assertEquals(1, connections.get())
            assertEquals(1, callbacks.get())
            assertFalse(transport.isConnected())
            transport.connect()
            transport.close()
            transport.close()
            assertEquals(1, connections.get())
            assertEquals(1, callbacks.get())
            assertFalse(transport.send(byteArrayOf(1)))
            assertFalse(transport.endInput())
        } finally {
            transport.close()
            accepted?.close()
            listener.close()
        }
    }

    @Test
    fun localCloseFromEstablishedCallbackIsReentrantAndSuppressesOutputAndEnd() {
        val listener = ServerSocket(0, 1, InetAddress.getLoopbackAddress())
        listener.soTimeout = 3_000
        val connected = CountDownLatch(1)
        val ends = AtomicInteger()
        val received = AtomicInteger()
        lateinit var transport: TerminalTransport
        transport = TerminalTransport(
            checkNotNull(listener.inetAddress.hostAddress), listener.localPort,
            received = { received.incrementAndGet() },
            ended = { ends.incrementAndGet() },
            connected = { transport.close(); connected.countDown() },
        )
        var accepted: Socket? = null
        try {
            transport.connect()
            accepted = listener.accept()
            accepted.soTimeout = 3_000
            assertTrue(connected.await(3, TimeUnit.SECONDS))
            assertEquals(-1, accepted.getInputStream().read())
            assertEquals(0, received.get())
            assertEquals(0, ends.get())
            transport.connect()
            assertEquals(0, ends.get())
        } finally {
            transport.close()
            accepted?.close()
            listener.close()
        }
    }

    @Test
    fun closeBeforeConnectNeverEstablishesOrPublishesEnd() {
        val listener = ServerSocket(0, 1, InetAddress.getLoopbackAddress())
        val connections = AtomicInteger()
        val ends = AtomicInteger()
        val transport = TerminalTransport(
            checkNotNull(listener.inetAddress.hostAddress), listener.localPort,
            received = { fail("Closed transport delivered output") },
            ended = { ends.incrementAndGet() },
            connected = { connections.incrementAndGet() },
        )
        try {
            transport.close()
            transport.connect()
            transport.send(byteArrayOf(1))
            assertEquals(0, connections.get())
            assertEquals(0, ends.get())
        } finally {
            transport.close()
            listener.close()
        }
    }

    @Test
    fun queuedEstablishmentCannotPromoteAfterSocketEofBeforeDelivery() {
        val listener = ServerSocket(0, 1, InetAddress.getLoopbackAddress())
        listener.soTimeout = 3_000
        val queued = CountDownLatch(1)
        val ended = CountDownLatch(1)
        val readinessDelivery = AtomicReference<() -> Boolean>()
        val failure = AtomicReference<Throwable>()
        val lifecycle = TerminalViewLifecycle(
            cancelTimeout = {},
            connect = {},
            closeResources = {},
            failed = { fail("Unexpected view failure") },
        )
        lifecycle.ready()
        lateinit var transport: TerminalTransport
        transport = TerminalTransport(
            checkNotNull(listener.inetAddress.hostAddress), listener.localPort,
            received = { fail("Quiet socket unexpectedly delivered output") },
            ended = { failure.set(it); ended.countDown() },
            connected = {
                readinessDelivery.set { lifecycle.transportConnected(transport.isConnected()) }
                queued.countDown()
            },
        )
        var accepted: Socket? = null
        try {
            transport.connect()
            accepted = listener.accept()
            assertTrue(queued.await(3, TimeUnit.SECONDS))
            assertTrue(transport.isConnected())
            accepted.close()
            assertTrue(ended.await(3, TimeUnit.SECONDS))
            assertNull(failure.get())
            assertFalse(readinessDelivery.get().invoke())
            assertEquals(TerminalViewStatus.WAITING_FOR_OUTPUT, lifecycle.status)
            assertTrue(lifecycle.ended())
        } finally {
            lifecycle.dispose()
            transport.close()
            accepted?.close()
            listener.close()
        }
    }

    @Test
    fun offReaderFailureWaitsForAlreadyReadOutputAndKeepsItsCause() {
        val listener = ServerSocket(0, 1, InetAddress.getLoopbackAddress())
        listener.soTimeout = 3_000
        val receiving = CountDownLatch(1)
        val releaseOutput = CountDownLatch(1)
        val ended = CountDownLatch(1)
        val ends = AtomicInteger()
        val failure = AtomicReference<Throwable>()
        val received = AtomicReference<ByteArray>()
        val events = Collections.synchronizedList(mutableListOf<String>())
        val transport = TerminalTransport(
            checkNotNull(listener.inetAddress.hostAddress), listener.localPort,
            received = { bytes ->
                receiving.countDown()
                check(releaseOutput.await(3, TimeUnit.SECONDS)) { "Output publication was not released" }
                received.set(bytes)
                events.add("received")
            },
            ended = { error ->
                failure.set(error)
                ends.incrementAndGet()
                events.add("ended")
                ended.countDown()
            },
        )
        var accepted: Socket? = null
        try {
            transport.connect()
            val peer = listener.accept().also { accepted = it; it.soTimeout = 3_000 }
            // One byte guarantees that the complete payload is already inside received().
            peer.getOutputStream().apply { write(42); flush() }
            assertTrue(receiving.await(3, TimeUnit.SECONDS))
            // Exercise the common off-reader finish path synchronously, without a socket race.
            assertFalse(transport.send(ByteArray(1024 * 1024 + 1)))
            assertFalse(transport.isConnected())
            assertEquals(-1, peer.getInputStream().read())
            assertEquals(0, ends.get())
            assertEquals(1L, ended.count)
            assertTrue(events.isEmpty())
            releaseOutput.countDown()
            assertTrue(ended.await(3, TimeUnit.SECONDS))
            assertArrayEquals(byteArrayOf(42), received.get())
            assertEquals(listOf("received", "ended"), events.toList())
            assertTrue(failure.get() is IllegalArgumentException)
            assertEquals("Terminal input is too large", failure.get().message)
            transport.close()
            assertEquals(1, ends.get())
        } finally {
            releaseOutput.countDown()
            transport.close()
            accepted?.close()
            listener.close()
        }
    }

    @Test
    fun explicitCloseDuringOutputPublicationStillSuppressesCompletion() {
        val listener = ServerSocket(0, 1, InetAddress.getLoopbackAddress())
        listener.soTimeout = 3_000
        val receiving = CountDownLatch(1)
        val releaseOutput = CountDownLatch(1)
        val published = CountDownLatch(1)
        val ended = CountDownLatch(1)
        val transport = TerminalTransport(
            checkNotNull(listener.inetAddress.hostAddress), listener.localPort,
            received = {
                receiving.countDown()
                check(releaseOutput.await(3, TimeUnit.SECONDS)) { "Output publication was not released" }
                published.countDown()
            },
            ended = { ended.countDown() },
        )
        var accepted: Socket? = null
        try {
            transport.connect()
            val peer = listener.accept().also { accepted = it; it.soTimeout = 3_000 }
            peer.getOutputStream().apply { write(42); flush() }
            assertTrue(receiving.await(3, TimeUnit.SECONDS))
            transport.close()
            assertEquals(-1, peer.getInputStream().read())
            assertFalse(transport.send(ByteArray(1024 * 1024 + 1)))
            releaseOutput.countDown()
            assertTrue(published.await(3, TimeUnit.SECONDS))
            assertFalse(ended.await(100, TimeUnit.MILLISECONDS))
        } finally {
            releaseOutput.countDown()
            transport.close()
            accepted?.close()
            listener.close()
        }
    }
}
