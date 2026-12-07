package com.smallthingz.centeral.transfer

import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

/** Exercises the production frame-to-byte-array boundary; native dispatch is owned by Rust tests. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], manifest = Config.NONE)
class FileTransferProviderWriteTest {
    @Test fun maximumChunkPreservesAllBytePatternsAndOpaqueSession() {
        val bytes = ByteArray(MAX_TRANSFER_CHUNK) { it.toByte() }
        val frame = TransferFrame.Chunk(71L, bytes)
        var calls = 0
        FileTransferProvider.writeFrame("opaque session/one", frame) { session, payload ->
            calls++
            assertEquals("opaque session/one", session)
            assertEquals(MAX_TRANSFER_FRAME, payload.size)
            assertArrayEquals(frame.encode(), payload)
            val decoded = TransferFrame.decode(payload) as TransferFrame.Chunk
            assertEquals(71L, decoded.offset)
            assertArrayEquals(bytes, decoded.bytes)
            JSONObject().put("result", "applied")
        }
        assertEquals(1, calls)
    }

    @Test fun preferredChunkUsesExactlyOneCurrentReliablePayloadAtProductionWriteBoundary() {
        val bytes = ByteArray(PREFERRED_TRANSFER_CHUNK) { (it % 251).toByte() }
        val frame = TransferFrame.Chunk(MAX_TRANSFER_CHUNK.toLong() + 7, bytes)
        for (observed in listOf(false, true)) {
            var calls = 0
            val records = mutableListOf<String>()
            val aggregate = SenderAggregate(1, { 1 }, records::add)
            val send: (String, ByteArray) -> JSONObject = { session, payload ->
                calls++
                assertEquals("opaque preferred session", session)
                assertEquals(65_536, payload.size)
                val decoded = TransferFrame.decode(payload) as TransferFrame.Chunk
                assertEquals(frame.offset, decoded.offset)
                assertArrayEquals(bytes, decoded.bytes)
                JSONObject().put("result", "applied")
            }
            if (observed) {
                aggregate.measure(SenderStage.StagedRead) { Unit }
                FileTransferProvider.writeObservedChunkFrame("opaque preferred session", frame, aggregate, send)
                aggregate.emitCompleted(TransferTimingSummary(bytes.size.toLong(), 1, 0))
                assertEquals(1, records.size)
            } else FileTransferProvider.writeFrame("opaque preferred session", frame, send)
            assertEquals(1, calls)
        }
    }

    @Test fun checkpointAndTerminalFramesUseTheSameBinaryEncoding() {
        val frames = listOf(TransferFrame.Checkpoint(65536L), TransferFrame.Finish, TransferFrame.Complete, TransferFrame.Cancel)
        val received = mutableListOf<ByteArray>()
        for (frame in frames) {
            FileTransferProvider.writeFrame("session", frame) { _, payload ->
                received += payload
                JSONObject().put("result", "applied")
            }
        }
        assertEquals(frames.size, received.size)
        frames.zip(received).forEach { (frame, bytes) -> assertArrayEquals(frame.encode(), bytes) }
    }

    @Test fun oversizedFrameNeverCallsTheNativeBoundary() {
        var calls = 0
        assertThrows(IllegalArgumentException::class.java) {
            FileTransferProvider.writeFrame("session", TransferFrame.Chunk(0L, ByteArray(MAX_TRANSFER_CHUNK + 1))) { _, _ ->
                calls++
                JSONObject().put("result", "applied")
            }
        }
        assertEquals(0, calls)
    }

    @Test fun uncertainWriteKeepsOriginalFailureAndDoesNotReplayOrFallBack() {
        var calls = 0
        val failure = TransferProviderFailure("network")
        val actual = assertThrows(TransferProviderFailure::class.java) {
            FileTransferProvider.writeFrame("session", TransferFrame.Chunk(0L, byteArrayOf(0, -1, -128))) { _, _ ->
                calls++
                throw failure
            }
        }
        assertSame(failure, actual)
        assertEquals(1, calls)
    }

    @Test fun unexpectedResponseCannotBecomeAppliedOrCauseAnotherWrite() {
        var calls = 0
        assertThrows(IllegalStateException::class.java) {
            FileTransferProvider.writeFrame("session", TransferFrame.Finish) { _, _ ->
                calls++
                JSONObject().put("result", "events")
            }
        }
        assertEquals(1, calls)
    }
    @Test fun observedChunkUsesOriginalBytesOnceAndIncludesResponseValidation() {
        val records = mutableListOf<String>()
        val ticks = listOf(0L, 2L, 3L, 8L, 10L, 30L).iterator()
        val aggregate = SenderAggregate(1, { ticks.next() }, records::add)
        aggregate.measure(SenderStage.StagedRead) { Unit }
        val chunk = TransferFrame.Chunk(0, byteArrayOf(0, -1, -128))
        var calls = 0
        FileTransferProvider.writeObservedChunkFrame("opaque", chunk, aggregate) { session, bytes ->
            calls++
            assertEquals("opaque", session)
            assertArrayEquals(chunk.encode(), bytes)
            JSONObject().put("result", "applied")
        }
        aggregate.emitCompleted(TransferTimingSummary(3, 50, 0))
        assertEquals(1, calls)
        assertTrue(records.single().contains("frame_encode_total_ns=5"))
        assertTrue(records.single().contains("local_write_call_total_ns=20"))
        assertFalse(ticks.hasNext())
    }

    @Test fun observedWriteFailureAndBadResponseNeverReplayOrEmitSuccess() {
        for (badResponse in listOf(false, true)) {
            val records = mutableListOf<String>()
            val aggregate = SenderAggregate(1, { 1 }, records::add)
            aggregate.measure(SenderStage.StagedRead) { Unit }
            val original = IllegalStateException("uncertain write")
            var calls = 0
            val failure = assertThrows(IllegalStateException::class.java) {
                FileTransferProvider.writeObservedChunkFrame("opaque", TransferFrame.Chunk(0, byteArrayOf(1)), aggregate) { _, _ ->
                    calls++
                    if (!badResponse) throw original
                    JSONObject().put("result", "events")
                }
            }
            if (!badResponse) assertSame(original, failure)
            aggregate.emitCompleted(TransferTimingSummary(1, 1, 0))
            assertTrue(records.isEmpty())
            assertEquals(1, calls)
        }
        var calls = 0
        val aggregate = SenderAggregate(1, { error("diagnostic clock") }) { error("No valid record") }
        FileTransferProvider.writeObservedChunkFrame("opaque", TransferFrame.Chunk(0, byteArrayOf(1)), aggregate) { _, _ ->
            calls++
            JSONObject().put("result", "applied")
        }
        assertEquals(1, calls)
    }

}
