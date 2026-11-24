package com.smallthingz.centeralssh

import org.junit.Assert.*
import org.junit.Test
import java.io.ByteArrayInputStream
import java.io.EOFException
import java.io.IOException
import java.io.InputStream

/** Exact bytes from the Rust terminal_stream v1 contract, without sockets or Android state. */
class TerminalStreamCodecTest {
    private val ready = bytes(0, 0, 0, 7, 0x81, 0, 1, 0, 132, 0, 43)

    @Test fun clientFramesMatchRustGoldenBytes() {
        assertArrayEquals(bytes(0, 0, 0, 7, 1, 0, 1, 0, 132, 0, 43),
            TerminalStreamCodec.encodeHello(TerminalSize(132, 43)))
        assertArrayEquals(bytes(0, 0, 0, 5, 2, 0, 0xff, 13, 10),
            TerminalStreamCodec.encodeInput(bytes(0, 0xff, 13, 10)))
        assertArrayEquals(bytes(0, 0, 0, 5, 3, 0, 80, 0, 24),
            TerminalStreamCodec.encodeResize(TerminalSize(80, 24)))
        assertArrayEquals(bytes(0, 0, 0, 1, 4), TerminalStreamCodec.encodeEndInput())
    }

    @Test fun protocolAdvertisementNeverFallsBackFromAnExplicitUnknownValue() {
        assertEquals(TerminalProtocol.LEGACY, TerminalProtocol.fromAdvertisement(null))
        assertEquals(TerminalProtocol.PTY_V1, TerminalProtocol.fromAdvertisement("centeral.pty.v1"))
        for (value in listOf("", "raw", "centeral.pty.v2", "CENTERAL.PTY.V1", " centeral.pty.v1")) {
            val failure = assertThrows(IllegalArgumentException::class.java) {
                TerminalProtocol.fromAdvertisement(value)
            }
            assertEquals("This terminal protocol is not supported. Update Centeral before connecting.",
                failure.message)
        }
    }

    @Test fun outgoingBoundsRejectInvalidDimensionsAndDataWithoutTruncation() {
        for ((columns, rows) in listOf(0 to 24, 80 to 0, -1 to 24, 80 to -1,
            4097 to 24, 80 to 4097, Int.MAX_VALUE to 24)) {
            assertThrows(IllegalArgumentException::class.java) { TerminalSize(columns, rows) }
        }
        assertArrayEquals(bytes(0, 0, 0, 5, 3, 0, 1, 16, 0),
            TerminalStreamCodec.encodeResize(TerminalSize(1, 4096)))
        assertThrows(IllegalArgumentException::class.java) { TerminalStreamCodec.encodeInput(byteArrayOf()) }
        assertThrows(IllegalArgumentException::class.java) {
            TerminalStreamCodec.encodeInput(ByteArray(65_537))
        }
        val payload = ByteArray(65_536) { (it % 256).toByte() }
        val encoded = TerminalStreamCodec.encodeInput(payload)
        assertArrayEquals(bytes(0, 1, 0, 1, 2), encoded.copyOfRange(0, 5))
        assertArrayEquals(payload, encoded.copyOfRange(5, encoded.size))
        payload[0] = 77
        assertEquals(0, encoded[5].toInt())
    }

    @Test fun serverGoldenFramesPreserveBinaryOutputExitCodesAndUtf8Error() {
        val stream = ByteArrayInputStream(ready +
            bytes(0, 0, 0, 6, 0x82, 0x1b, 91, 50, 74, 0xff) +
            bytes(0, 0, 0, 6, 0x83, 1, 0xff, 0xff, 0xff, 0xff) +
            bytes(0, 0, 0, 2, 0x83, 0) +
            bytes(0, 0, 0, 6, 0x84, 99, 97, 102, 0xc3, 0xa9))
        assertEquals(TerminalServerFrame.Ready(TerminalSize(132, 43)),
            TerminalStreamCodec.readServer(stream))
        assertArrayEquals(bytes(0x1b, 91, 50, 74, 0xff),
            (TerminalStreamCodec.readServer(stream) as TerminalServerFrame.Output).bytes)
        assertEquals(TerminalServerFrame.Exited(-1), TerminalStreamCodec.readServer(stream))
        assertEquals(TerminalServerFrame.Exited(null), TerminalStreamCodec.readServer(stream))
        assertEquals(TerminalServerFrame.Error("caf\u00e9"), TerminalStreamCodec.readServer(stream))
        assertNull(TerminalStreamCodec.readServer(stream))
        for (code in listOf(Int.MIN_VALUE, 0, Int.MAX_VALUE)) {
            val frame = bytes(0, 0, 0, 6, 0x83, 1,
                code ushr 24, code ushr 16, code ushr 8, code)
            assertEquals(TerminalServerFrame.Exited(code),
                TerminalStreamCodec.readServer(ByteArrayInputStream(frame)))
        }
    }

    @Test fun fragmentedFramesAndZeroBulkReadsCheckTheDeadlineBeforeEveryRead() {
        for (zeroBulk in listOf(false, true)) {
            val stream = GuardedStream(ready + bytes(0, 0, 0, 4, 0x82, 0xe2, 0x82, 0xac), zeroBulk)
            assertEquals(TerminalServerFrame.Ready(TerminalSize(132, 43)),
                TerminalStreamCodec.readServer(stream, stream::beforeRead))
            assertArrayEquals(bytes(0xe2, 0x82, 0xac),
                (TerminalStreamCodec.readServer(stream, stream::beforeRead) as TerminalServerFrame.Output).bytes)
            assertNull(TerminalStreamCodec.readServer(stream, stream::beforeRead))
            assertEquals(stream.readCalls, stream.deadlineCalls)
            assertFalse(stream.armed)
            if (zeroBulk) assertTrue(stream.zeroBulkCalls > 0)
        }
    }

    @Test fun outputFramesDoNotDecodeOrRepairUtf8AcrossTheirBoundaries() {
        val stream = ByteArrayInputStream(bytes(0, 0, 0, 3, 0x82, 0xe2, 0x82) +
            bytes(0, 0, 0, 3, 0x82, 0xac, 0xff))
        val first = TerminalStreamCodec.readServer(stream) as TerminalServerFrame.Output
        val second = TerminalStreamCodec.readServer(stream) as TerminalServerFrame.Output
        assertArrayEquals(bytes(0xe2, 0x82), first.bytes)
        assertArrayEquals(bytes(0xac, 0xff), second.bytes)
        assertNull(TerminalStreamCodec.readServer(stream))
    }

    @Test fun onlyBoundaryEofIsCleanAndEveryPartialPrefixOrBodyFails() {
        assertNull(TerminalStreamCodec.readServer(ByteArrayInputStream(byteArrayOf())))
        val completeFrames = listOf(ready,
            bytes(0, 0, 0, 2, 0x82, 42),
            bytes(0, 0, 0, 6, 0x83, 1, 0, 0, 0, 0),
            bytes(0, 0, 0, 3, 0x84, 0xc3, 0xa9))
        for (frame in completeFrames) for (length in 1 until frame.size) {
            assertThrows("Truncated frame length " + length, EOFException::class.java) {
                TerminalStreamCodec.readServer(ByteArrayInputStream(frame.copyOf(length)))
            }
        }
    }

    @Test fun bodyLengthIsUnsignedBoundedAndRejectedBeforeReadingAnyBody() {
        for (prefix in listOf(bytes(0, 0, 0, 0), bytes(0, 1, 0, 2),
            bytes(0x80, 0, 0, 0), bytes(0xff, 0xff, 0xff, 0xff))) {
            val stream = object : InputStream() {
                var position = 0
                override fun read(): Int {
                    assertTrue("An invalid prefix must not trigger a body read", position < prefix.size)
                    return prefix[position++].toInt() and 0xff
                }
            }
            assertThrows(IOException::class.java) { TerminalStreamCodec.readServer(stream) }
            assertEquals(4, stream.position)
        }
        val payload = ByteArray(65_536) { (it % 256).toByte() }
        val frame = bytes(0, 1, 0, 1, 0x82) + payload
        assertArrayEquals(payload,
            (TerminalStreamCodec.readServer(ByteArrayInputStream(frame)) as TerminalServerFrame.Output).bytes)
    }

    @Test fun serverDirectionNegotiationDimensionsAndExitShapesAreStrict() {
        val invalid = listOf(
            bytes(0, 0, 0, 2, 2, 42),
            bytes(0, 0, 0, 1, 0x85),
            bytes(0, 0, 0, 1, 0x82),
            bytes(0, 0, 0, 7, 0x81, 0, 2, 0, 80, 0, 24),
            bytes(0, 0, 0, 6, 0x81, 0, 1, 0, 80, 24),
            bytes(0, 0, 0, 8, 0x81, 0, 1, 0, 80, 0, 24, 0),
            bytes(0, 0, 0, 7, 0x81, 0, 1, 0, 0, 0, 24),
            bytes(0, 0, 0, 7, 0x81, 0, 1, 0, 80, 16, 1),
            bytes(0, 0, 0, 1, 0x83),
            bytes(0, 0, 0, 2, 0x83, 2),
            bytes(0, 0, 0, 3, 0x83, 0, 0),
            bytes(0, 0, 0, 5, 0x83, 1, 0, 0, 0),
        )
        for (frame in invalid) {
            assertThrows(IOException::class.java) {
                TerminalStreamCodec.readServer(ByteArrayInputStream(frame))
            }
        }
        assertEquals(TerminalServerFrame.Ready(TerminalSize(4096, 1)),
            TerminalStreamCodec.readServer(ByteArrayInputStream(bytes(0, 0, 0, 7, 0x81, 0, 1, 16, 0, 0, 1))))
    }

    @Test fun errorsRequireNonemptyBoundedStrictUtf8() {
        for (payload in listOf(byteArrayOf(), bytes(0xc3, 0x28), bytes(0x80),
            bytes(0xc0, 0xaf), bytes(0xed, 0xa0, 0x80), bytes(0xe2, 0x82), ByteArray(1025) { 65 })) {
            val bodyLength = payload.size + 1
            val frame = bytes(bodyLength ushr 24, bodyLength ushr 16,
                bodyLength ushr 8, bodyLength, 0x84) + payload
            assertThrows(IOException::class.java) {
                TerminalStreamCodec.readServer(ByteArrayInputStream(frame))
            }
        }
        val text = "x".repeat(1024)
        assertEquals(TerminalServerFrame.Error(text),
            TerminalStreamCodec.readServer(ByteArrayInputStream(bytes(0, 0, 4, 1, 0x84) + text.toByteArray())))
    }

    @Test fun deadlineFailurePropagatesBeforeTheNextUnderlyingRead() {
        val stream = ByteArrayInputStream(ready)
        val deadline = IOException("Absolute negotiation deadline reached")
        var calls = 0
        val failure = assertThrows(IOException::class.java) {
            TerminalStreamCodec.readServer(stream) {
                calls++
                if (calls == 3) throw deadline
            }
        }
        assertSame(deadline, failure)
        assertEquals(3, calls)
        assertEquals(ready.size - 4, stream.available())
    }

    private class GuardedStream(bytes: ByteArray, private val zeroBulk: Boolean) : InputStream() {
        private val input = ByteArrayInputStream(bytes)
        var armed = false
            private set
        var deadlineCalls = 0
            private set
        var readCalls = 0
            private set
        var zeroBulkCalls = 0
            private set

        fun beforeRead() {
            assertFalse("Two callbacks occurred without a read", armed)
            deadlineCalls++
            armed = true
        }

        private fun admit() {
            assertTrue("Every actual read needs its deadline callback", armed)
            armed = false
            readCalls++
        }

        override fun read(): Int {
            admit()
            return input.read()
        }

        override fun read(bytes: ByteArray, offset: Int, length: Int): Int {
            admit()
            if (zeroBulk) {
                zeroBulkCalls++
                return 0
            }
            return input.read(bytes, offset, minOf(length, 1))
        }
    }

    private fun bytes(vararg values: Int): ByteArray = ByteArray(values.size) { values[it].toByte() }
}
