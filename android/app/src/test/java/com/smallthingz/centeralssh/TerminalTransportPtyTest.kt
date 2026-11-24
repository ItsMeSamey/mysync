package com.smallthingz.centeralssh

import org.junit.Assert.*
import org.junit.Test
import java.io.ByteArrayOutputStream
import java.io.DataInputStream
import java.io.DataOutputStream
import java.io.EOFException
import java.net.InetAddress
import java.net.ServerSocket
import java.net.Socket
import java.net.SocketTimeoutException
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.ExecutorService
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicReference

/** Owned loopback protocol/lifecycle regressions, not native terminal or Provider qualification. */
class TerminalTransportPtyTest {
    private val initial = TerminalSize(132, 43)

    private class Fixture(
        timeoutMillis: Long = 15_000,
        holdOutput: Boolean = false,
    ) : AutoCloseable {
        val listener = ServerSocket(0, 1, InetAddress.getLoopbackAddress()).apply { soTimeout = 4_000 }
        val established = CountDownLatch(1)
        val finished = CountDownLatch(1)
        val receiving = CountDownLatch(1)
        val releaseOutput = CountDownLatch(if (holdOutput) 1 else 0)
        val connections = AtomicInteger()
        val completions = AtomicInteger()
        val failure = AtomicReference<Throwable?>()
        val events = CopyOnWriteArrayList<String>()
        val output = CopyOnWriteArrayList<ByteArray>()
        val transport = TerminalTransport(
            checkNotNull(listener.inetAddress.hostAddress), listener.localPort,
            received = { bytes ->
                receiving.countDown()
                check(releaseOutput.await(5, TimeUnit.SECONDS)) { "Test did not release owned output callback" }
                output += bytes
                events += "output"
            },
            ended = { error ->
                failure.set(error)
                completions.incrementAndGet()
                events += "ended"
                finished.countDown()
            },
            connected = {
                connections.incrementAndGet()
                events += "connected"
                established.countDown()
            },
            protocol = TerminalProtocol.PTY_V1,
            negotiationTimeoutMillis = timeoutMillis,
        )
        // Capture the exact owned executors before negotiation can retire its timer.
        private val owners = listOf("reader", "writer", "negotiationTimer").map { name ->
            TerminalTransport::class.java.getDeclaredField(name).let {
                it.isAccessible = true
                checkNotNull(it.get(transport) as? ExecutorService) { "Missing owned executor: $name" }
            }
        }
        var peer: Socket? = null
            private set

        fun connect(size: TerminalSize): Socket {
            transport.connect(size)
            return listener.accept().also { peer = it; it.soTimeout = 4_000 }
        }

        fun negotiate(size: TerminalSize): Socket = connect(size).also {
            assertArrayEquals(helloBody(size), readBody(it))
            send(it, ready(size))
            assertTrue("Exact Ready did not establish the session", established.await(4, TimeUnit.SECONDS))
            awaitNegotiationTimer()
            assertTrue(transport.isConnected())
        }

        fun awaitNegotiationTimer() {
            assertTrue("The negotiated session retained its deadline executor",
                owners.last().awaitTermination(5, TimeUnit.SECONDS))
            assertTrue(owners.last().isTerminated)
            assertFalse("Ready must retain the stream reader", owners[0].isShutdown)
            assertFalse("Ready must retain the ordered writer", owners[1].isShutdown)
        }

        fun awaitFinished() {
            assertTrue("Terminal did not publish completion", finished.await(4, TimeUnit.SECONDS))
            awaitOwners()
            assertEquals(1, completions.get())
            assertFalse(transport.isConnected())
        }

        fun awaitOwners() {
            owners.forEach {
                assertTrue("An exact owned transport executor survived closure", it.awaitTermination(5, TimeUnit.SECONDS))
                assertTrue(it.isTerminated)
            }
        }

        fun joinedOutput(): ByteArray = ByteArrayOutputStream().apply {
            output.forEach { write(it) }
        }.toByteArray()

        override fun close() {
            // Release a deliberately blocked callback before joins, even after a failed assertion.
            releaseOutput.countDown()
            var cleanup: Throwable? = null
            fun attempt(action: () -> Unit) {
                try { action() } catch (error: Throwable) {
                    if (cleanup == null) cleanup = error else checkNotNull(cleanup).addSuppressed(error)
                }
            }
            attempt { transport.close() }
            attempt { peer?.close() }
            attempt { listener.close() }
            owners.forEach { owner ->
                attempt {
                    assertTrue("An exact owned transport executor survived fixture cleanup",
                        owner.awaitTermination(5, TimeUnit.SECONDS))
                    assertTrue(owner.isTerminated)
                }
            }
            cleanup?.let { throw it }
        }
    }

    @Test fun inputQueuedBeforeConnectWaitsForExactReadyAndBinaryTailPrecedesExit() {
        for (exitCode in listOf<Int?>(null, 0)) Fixture().use { f ->
            val input = byteArrayOf(0, 0xff.toByte(), 13, 10, 27)
            assertTrue(f.transport.send(input))
            val peer = f.connect(initial)
            assertArrayEquals(helloBody(initial), readBody(peer))
            assertFalse(f.transport.isConnected())
            assertEquals(0, f.connections.get())
            // A bounded read observes that input has not overtaken negotiation.
            peer.soTimeout = 100
            assertThrows(SocketTimeoutException::class.java) { peer.getInputStream().read() }
            peer.soTimeout = 4_000
            send(peer, ready(initial))
            assertTrue(f.established.await(4, TimeUnit.SECONDS))
            f.awaitNegotiationTimer()
            assertTrue(f.transport.isConnected())
            assertArrayEquals(byteArrayOf(2) + input, readBody(peer))

            // UTF-8 code points deliberately cross frame boundaries; bytes are never decoded here.
            val first = byteArrayOf(0, 0xff.toByte(), 0xf0.toByte(), 0x9f.toByte())
            val second = byteArrayOf(0x98.toByte(), 0x80.toByte(), 27, 91, 50, 74)
            send(peer, frame(0x82, first) + frame(0x82, second) + exited(exitCode))
            f.awaitFinished()
            assertNull(f.failure.get())
            assertEquals(1, f.connections.get())
            assertArrayEquals(first + second, f.joinedOutput())
            assertEquals(listOf("connected", "output", "output", "ended"), f.events.toList())
            assertEquals(-1, peer.getInputStream().read())
            assertFalse(f.transport.send(input))
            assertFalse(f.transport.resize(TerminalSize(80, 24)))
            assertFalse(f.transport.endInput())
        }
    }

    @Test fun largeInputResizeAndReusableEofKeepCompleteFramesInOrder() {
        Fixture().use { f ->
            val peer = f.negotiate(initial)
            val payload = ByteArray(65_536 * 2 + 17) { ((it * 31 + 7) and 255).toByte() }
            val resized = TerminalSize(96, 31)
            val finalBytes = byteArrayOf(27, 91, 50, 48, 49, 126, 0xff.toByte())
            val afterEof = byteArrayOf(4, 10, 0)
            assertTrue(f.transport.send(payload))
            assertTrue(f.transport.resize(resized))
            assertTrue(f.transport.endInput(finalBytes))
            assertTrue(f.transport.send(afterEof))
            assertTrue(f.transport.endInput())
            assertTrue(f.transport.resize(initial))

            val reconstructed = ByteArrayOutputStream()
            for (expectedSize in listOf(65_536, 65_536, 17)) {
                val body = readBody(peer)
                assertEquals(2, body[0].toInt())
                assertEquals(expectedSize + 1, body.size)
                reconstructed.write(body, 1, body.size - 1)
            }
            assertArrayEquals(payload, reconstructed.toByteArray())
            assertArrayEquals(resizeBody(resized), readBody(peer))
            assertArrayEquals(byteArrayOf(2) + finalBytes, readBody(peer))
            assertArrayEquals(byteArrayOf(4), readBody(peer))
            assertArrayEquals(byteArrayOf(2) + afterEof, readBody(peer))
            assertArrayEquals(byteArrayOf(4), readBody(peer))
            assertArrayEquals(resizeBody(initial), readBody(peer))
            assertTrue(f.transport.isConnected())
            assertEquals(1L, f.finished.count)
            send(peer, frame(0x82, byteArrayOf(42)) + exited(0))
            f.awaitFinished()
            assertNull(f.failure.get())
            assertArrayEquals(byteArrayOf(42), f.joinedOutput())
        }
    }

    @Test fun unsupportedVersionWrongDimensionsAndPrematureFramesNeverAdmitQueuedInput() {
        val invalid = listOf(
            ready(TerminalSize(131, 43)),
            ready(initial, version = 2),
            frame(0x82, byteArrayOf(42)),
            exited(0),
        )
        for (response in invalid) Fixture().use { f ->
            assertTrue(f.transport.send(byteArrayOf(99)))
            val peer = f.connect(initial)
            assertArrayEquals(helloBody(initial), readBody(peer))
            send(peer, response)
            f.awaitFinished()
            val failure = f.failure.get()
            assertTrue(failure is TerminalTransportFailure)
            assertEquals(TerminalTransportStage.NEGOTIATE, (failure as TerminalTransportFailure).stage)
            assertEquals(0, f.connections.get())
            assertTrue(f.output.isEmpty())
            assertEquals(listOf("ended"), f.events.toList())
            assertEquals(-1, peer.getInputStream().read())
        }
    }

    @Test fun duplicateReadyAndMissingOrPartialExitAreStreamFailures() {
        data class Case(val bytes: ByteArray, val halfClose: Boolean, val eof: Boolean)
        val cases = listOf(
            Case(ready(initial), halfClose = false, eof = false),
            Case(byteArrayOf(), halfClose = true, eof = true),
            Case(byteArrayOf(0, 0), halfClose = true, eof = true),
            Case(byteArrayOf(0, 0, 0, 3, 0x82.toByte(), 42), halfClose = true, eof = true),
        )
        for (case in cases) Fixture().use { f ->
            val peer = f.negotiate(initial)
            send(peer, case.bytes)
            if (case.halfClose) peer.shutdownOutput()
            f.awaitFinished()
            val failure = f.failure.get()
            assertTrue(failure is TerminalTransportFailure)
            failure as TerminalTransportFailure
            assertEquals(TerminalTransportStage.STREAM, failure.stage)
            if (case.eof) assertTrue(failure.cause is EOFException)
            assertEquals(1, f.connections.get())
            assertTrue(f.output.isEmpty())
            assertEquals(listOf("connected", "ended"), f.events.toList())
        }
    }

    @Test fun nonzeroExitRetainsRemoteStatusAndAllPriorOutput() {
        for (code in listOf(7, -1)) Fixture().use { f ->
            val peer = f.negotiate(initial)
            val tail = byteArrayOf(69, 82, 82, 10, 0xff.toByte())
            send(peer, frame(0x82, tail) + exited(code))
            f.awaitFinished()
            val failure = f.failure.get()
            assertTrue(failure is TerminalProcessExit)
            assertEquals(code, (failure as TerminalProcessExit).code)
            assertArrayEquals(tail, f.joinedOutput())
            assertEquals(listOf("connected", "output", "ended"), f.events.toList())
        }
    }

    @Test fun explicitServerErrorSurfacesDuringNegotiationAndStreaming() {
        for (afterReady in listOf(false, true)) Fixture().use { f ->
            val peer = if (afterReady) f.negotiate(initial) else f.connect(initial).also {
                assertArrayEquals(helloBody(initial), readBody(it))
            }
            send(peer, frame(0x84, "Terminal could not start".toByteArray(Charsets.UTF_8)))
            f.awaitFinished()
            val failure = f.failure.get()
            assertTrue(failure is TerminalTransportFailure)
            failure as TerminalTransportFailure
            assertEquals(if (afterReady) TerminalTransportStage.STREAM else TerminalTransportStage.NEGOTIATE,
                failure.stage)
            assertTrue(failure.cause?.message.orEmpty().contains("Terminal could not start"))
            assertEquals(if (afterReady) 1 else 0, f.connections.get())
            assertTrue(f.output.isEmpty())
        }
    }

    @Test fun partialReadyDeadlineClosesSocketAndAllOwnersWithoutAdmittingInput() {
        Fixture(timeoutMillis = 1_000).use { f ->
            assertTrue(f.transport.send(byteArrayOf(88)))
            val peer = f.connect(initial)
            assertArrayEquals(helloBody(initial), readBody(peer))
            send(peer, byteArrayOf(0))
            f.awaitFinished()
            val failure = f.failure.get()
            assertTrue(failure is TerminalTransportFailure)
            failure as TerminalTransportFailure
            assertEquals(TerminalTransportStage.NEGOTIATE, failure.stage)
            assertTrue(failure.cause is SocketTimeoutException)
            assertEquals(0, f.connections.get())
            assertTrue(f.output.isEmpty())
            assertEquals(-1, peer.getInputStream().read())
            assertFalse(f.transport.send(byteArrayOf(89)))
        }
    }

    @Test fun explicitCloseDuringNegotiationSuppressesCompletionAndClosesEveryOwner() {
        Fixture().use { f ->
            val peer = f.connect(initial)
            assertArrayEquals(helloBody(initial), readBody(peer))
            assertTrue(f.transport.send(byteArrayOf(90)))
            f.transport.close()
            f.awaitOwners()
            assertEquals(-1, peer.getInputStream().read())
            assertEquals(0, f.connections.get())
            assertEquals(0, f.completions.get())
            assertTrue(f.events.isEmpty())
            assertFalse(f.transport.isConnected())
            assertFalse(f.transport.resize(initial))
        }
    }

    @Test fun closeBeforeConnectRetiresAllPtyOwnersAndNeverStartsNegotiation() {
        Fixture().use { f ->
            f.transport.close()
            f.awaitOwners()
            f.transport.connect(initial)
            assertFalse(f.transport.send(byteArrayOf(90)))
            assertFalse(f.transport.resize(initial))
            assertFalse(f.transport.endInput())
            assertFalse(f.transport.isConnected())
            assertEquals(0, f.connections.get())
            assertEquals(0, f.completions.get())
            assertTrue(f.events.isEmpty())
            assertTrue(f.output.isEmpty())
        }
    }

    @Test fun offReaderFailureKeepsAcceptedOutputBeforeItsSingleCompletion() {
        Fixture(holdOutput = true).use { f ->
            val peer = f.negotiate(initial)
            send(peer, frame(0x82, byteArrayOf(0, 0xff.toByte(), 42)))
            assertTrue(f.receiving.await(4, TimeUnit.SECONDS))
            assertFalse(f.transport.send(ByteArray(1024 * 1024 + 1)))
            assertFalse(f.transport.isConnected())
            assertEquals(-1, peer.getInputStream().read())
            assertEquals(0, f.completions.get())
            assertEquals(listOf("connected"), f.events.toList())
            f.releaseOutput.countDown()
            f.awaitFinished()
            assertTrue(f.failure.get() is IllegalArgumentException)
            assertEquals("Terminal input is too large", f.failure.get()?.message)
            assertArrayEquals(byteArrayOf(0, 0xff.toByte(), 42), f.joinedOutput())
            assertEquals(listOf("connected", "output", "ended"), f.events.toList())
        }
    }

    @Test fun localCloseDuringOutputPublicationDoesNotInventRemoteCompletion() {
        Fixture(holdOutput = true).use { f ->
            val peer = f.negotiate(initial)
            send(peer, frame(0x82, byteArrayOf(43)))
            assertTrue(f.receiving.await(4, TimeUnit.SECONDS))
            f.transport.close()
            assertEquals(-1, peer.getInputStream().read())
            f.releaseOutput.countDown()
            f.awaitOwners()
            assertArrayEquals(byteArrayOf(43), f.joinedOutput())
            assertEquals(listOf("connected", "output"), f.events.toList())
            assertEquals(0, f.completions.get())
            assertEquals(1L, f.finished.count)
        }
    }

    @Test fun queuedInputByteBudgetAppliesBeforeNegotiationAndReleasesAllOwners() {
        Fixture().use { f ->
            assertTrue(f.transport.send(ByteArray(1024 * 1024)))
            assertFalse(f.transport.send(byteArrayOf(1)))
            f.awaitFinished()
            assertTrue(f.failure.get() is IllegalStateException)
            assertEquals("Terminal input queue is full", f.failure.get()?.message)
            assertEquals(0, f.connections.get())
            assertTrue(f.output.isEmpty())
            assertFalse(f.transport.endInput())
            assertFalse(f.transport.resize(initial))
        }
    }

    companion object {
        // Encode the published protocol independently of TerminalStreamCodec.
        private fun helloBody(size: TerminalSize): ByteArray = byteArrayOf(1) + versionAndSize(1, size)
        private fun resizeBody(size: TerminalSize): ByteArray = ByteArrayOutputStream().apply {
            DataOutputStream(this).apply { writeByte(3); writeShort(size.columns); writeShort(size.rows) }
        }.toByteArray()
        private fun versionAndSize(version: Int, size: TerminalSize): ByteArray = ByteArrayOutputStream().apply {
            DataOutputStream(this).apply { writeShort(version); writeShort(size.columns); writeShort(size.rows) }
        }.toByteArray()
        private fun ready(size: TerminalSize, version: Int = 1): ByteArray = frame(0x81, versionAndSize(version, size))
        private fun exited(code: Int?): ByteArray = frame(0x83, ByteArrayOutputStream().apply {
            DataOutputStream(this).apply {
                writeByte(if (code == null) 0 else 1)
                if (code != null) writeInt(code)
            }
        }.toByteArray())
        private fun frame(tag: Int, payload: ByteArray): ByteArray = ByteArrayOutputStream().apply {
            DataOutputStream(this).apply { writeInt(payload.size + 1); writeByte(tag); write(payload) }
        }.toByteArray()
        private fun readBody(peer: Socket): ByteArray {
            val input = DataInputStream(peer.getInputStream())
            val length = input.readInt()
            check(length in 1..65_537) { "Client sent an invalid frame length: $length" }
            return ByteArray(length).also(input::readFully)
        }
        private fun send(peer: Socket, bytes: ByteArray) {
            peer.getOutputStream().apply { write(bytes); flush() }
        }
    }
}
