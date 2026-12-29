package com.smallthingz.centeral.transfer

import android.app.Application
import java.nio.ByteBuffer
import java.nio.ByteOrder
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

/** Pure wire/identity tests; no JNI, Provider, filesystem transfer, or network. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
class FileTransferProtocolTest {
    private fun goldens(): JSONObject {
        val input = requireNotNull(javaClass.getResourceAsStream("/file-transfer-v1.json")) {
            "Expose the canonical centeral/tests/protocol/file-transfer-v1.json as a test resource"
        }
        return input.bufferedReader(Charsets.UTF_8).use { JSONObject(it.readText()) }
    }

    private fun unhex(text: String): ByteArray {
        require(text.length % 2 == 0)
        return ByteArray(text.length / 2) { text.substring(it * 2, it * 2 + 2).toInt(16).toByte() }
    }

    private fun expected(row: JSONObject): TransferFrame = when (row.getString("kind")) {
        "chunk" -> TransferFrame.Chunk(row.getString("offset").toLong(), unhex(row.getString("data_hex")))
        "checkpoint" -> TransferFrame.Checkpoint(row.getString("offset").toLong())
        "finish" -> TransferFrame.Finish
        "complete" -> TransferFrame.Complete
        "cancel" -> TransferFrame.Cancel
        else -> error("Unknown fixed fixture kind")
    }

    private fun assertFrame(expected: TransferFrame, actual: TransferFrame) {
        assertEquals(expected.javaClass, actual.javaClass)
        when (expected) {
            is TransferFrame.Chunk -> {
                actual as TransferFrame.Chunk
                assertEquals(expected.offset, actual.offset)
                assertArrayEquals(expected.bytes, actual.bytes)
            }
            is TransferFrame.Checkpoint -> assertEquals(expected.nextOffset, (actual as TransferFrame.Checkpoint).nextOffset)
            else -> assertEquals(expected, actual)
        }
    }

    private fun rejects(block: () -> Unit) { assertThrows(Exception::class.java) { block() } }
    private fun offer(): TransferOffer = TransferOffer.fromJson(JSONObject(goldens().getString("offer_json")))
    private fun binding() = TransferBinding("com.smallthingz.centeral.files.qa", "11".repeat(32),
        "22".repeat(32), "33".repeat(32), offer())

    @Test fun fixedSdkWireExamplesEncodeAndDecodeExactly() {
        val fixed = goldens()
        assertEquals(1, fixed.getInt("schema_version"))
        assertEquals(TRANSFER_PROTOCOL, fixed.getString("protocol"))
        assertEquals(OFFER_METADATA_KEY, fixed.getString("offer_metadata_key"))
        val rows = fixed.getJSONArray("frames")
        for (index in 0 until rows.length()) {
            val row = rows.getJSONObject(index)
            val wire = unhex(row.getString("encoded_hex"))
            val frame = expected(row)
            assertArrayEquals(row.getString("name"), wire, frame.encode())
            assertFrame(frame, TransferFrame.decode(wire))
        }
        assertEquals(offer(), TransferOffer.fromMetadata(JSONObject().put(OFFER_METADATA_KEY, fixed.getString("offer_json"))))
    }

    @Test fun everyFrameSplitAndCoalescedControlFramesPreserveBoundaries() {
        val first = TransferFrame.Chunk(7, byteArrayOf(0, 1, 127, -128, -1))
        val frames = listOf(first, TransferFrame.Checkpoint(12), TransferFrame.Finish,
            TransferFrame.Complete, TransferFrame.Cancel)
        val wire = frames.fold(ByteArray(0)) { bytes, frame -> bytes + frame.encode() }
        for (cut in 0..wire.size) {
            val decoder = TransferFrameDecoder()
            val actual = decoder.push(wire.copyOfRange(0, cut)) + decoder.push(wire.copyOfRange(cut, wire.size))
            decoder.finish()
            assertEquals("split at $cut", frames.size, actual.size)
            frames.zip(actual).forEach { (expected, observed) -> assertFrame(expected, observed) }
        }
        val decoder = TransferFrameDecoder()
        val actual = wire.flatMap { decoder.push(byteArrayOf(it)) }
        decoder.finish()
        assertEquals(frames.size, actual.size)
        frames.zip(actual).forEach { (expected, observed) -> assertFrame(expected, observed) }
    }

    @Test fun decoderOwnsWholeChunksAndBufferedPrefixes() {
        val chunk = TransferFrame.Chunk(13, ByteArray(PREFERRED_TRANSFER_CHUNK) { it.toByte() })
        val wire = chunk.encode()
        val decoder = TransferFrameDecoder()
        val whole = decoder.push(wire).single()
        val prefix = wire.copyOfRange(0, 20)
        val tail = wire.copyOfRange(20, wire.size)
        assertTrue(decoder.push(prefix).isEmpty())
        prefix.fill(0)
        wire.fill(0)
        val split = decoder.push(tail).single()
        tail.fill(0)
        decoder.finish()
        assertFrame(chunk, whole)
        assertFrame(chunk, split)
    }

    @Test fun malformedTailPoisonsPushContainingValidFrame() {
        val decoder = TransferFrameDecoder()
        val valid = TransferFrame.Finish.encode()
        rejects { decoder.push(valid + valid.copyOf().also { it[8] = 127 }) }
        rejects { decoder.push(valid) }
        rejects { decoder.finish() }
    }

    @Test fun maximumChunkCanSpanProviderEventsAndPrefixFollowingFrame() {
        val chunk = TransferFrame.Chunk(Long.MAX_VALUE, ByteArray(MAX_TRANSFER_CHUNK) { (it % 251).toByte() })
        val chunkWire = chunk.encode()
        assertEquals(MAX_TRANSFER_FRAME, chunkWire.size)
        val finishWire = TransferFrame.Finish.encode()
        val decoder = TransferFrameDecoder()
        assertTrue(decoder.push(chunkWire.copyOfRange(0, 8)).isEmpty())
        val first = decoder.push(chunkWire.copyOfRange(8, chunkWire.size) + finishWire.copyOfRange(0, 8))
        assertEquals(1, first.size)
        assertFrame(chunk, first.single())
        assertEquals(listOf(TransferFrame.Finish), decoder.push(finishWire.copyOfRange(8, finishWire.size)))
        decoder.finish()
    }

    @Test fun truncationAndEofMakeDecoderTerminal() {
        val frame = TransferFrame.Chunk(0, byteArrayOf(42)).encode()
        for (cut in 1 until frame.size) {
            val decoder = TransferFrameDecoder()
            assertTrue(decoder.push(frame.copyOfRange(0, cut)).isEmpty())
            rejects { decoder.finish() }
            rejects { decoder.push(frame.copyOfRange(cut, frame.size)) }
        }
        val complete = TransferFrameDecoder()
        complete.push(TransferFrame.Complete.encode())
        complete.finish()
        rejects { complete.push(TransferFrame.Finish.encode()) }
        val empty = TransferFrameDecoder()
        empty.finish()
        rejects { empty.push(ByteArray(0)) }
    }

    @Test fun malformedInputPoisonsTheDecoderWithoutResynchronization() {
        val badFrames = listOf(
            unhex("005446310000000102"), // wrong magic
            unhex("435446310000000002"), // zero payload
            unhex("43544631ffffffff"), // excessive/unsigned length
            unhex("43544631000000017f"), // unknown tag
            unhex("4354463100000009000000000000000000"), // empty chunk
            ByteArray(MAX_TRANSFER_FRAME + 1),
        )
        for (bad in badFrames) {
            val decoder = TransferFrameDecoder()
            rejects { decoder.push(bad) }
            rejects { decoder.push(TransferFrame.Finish.encode()) }
            rejects { decoder.finish() }
        }
    }

    @Test fun encoderAndDecoderRejectInvalidLengthsAndUnsupportedUnsignedOffsets() {
        rejects { TransferFrame.Chunk(0, ByteArray(0)).encode() }
        rejects { TransferFrame.Chunk(0, ByteArray(MAX_TRANSFER_CHUNK + 1)).encode() }
        rejects { TransferFrame.Chunk(-1, byteArrayOf(1)).encode() }
        rejects { TransferFrame.Checkpoint(-1).encode() }
        rejects { TransferFrame.decode(TransferFrame.Finish.encode() + byteArrayOf(0)) }
        rejects { TransferFrame.decode(unhex("4354463100000009018000000000000000")) }
        val mismatch = TransferFrame.Complete.encode().also {
            ByteBuffer.wrap(it).order(ByteOrder.BIG_ENDIAN).putInt(4, 2)
        }
        rejects { TransferFrame.decode(mismatch) }
    }

    @Test fun portableBasenamesRejectPathsReservedNamesAndInvalidUnicode() {
        val fixed = goldens()
        fun checkNames(array: JSONArray, valid: Boolean) {
            for (index in 0 until array.length()) {
                val name = array.getString(index)
                assertEquals("filename case $index", valid, validTransferFileName(name))
            }
        }
        checkNames(fixed.getJSONArray("valid_file_names"), true)
        checkNames(fixed.getJSONArray("invalid_file_names"), false)
        assertTrue(validTransferFileName("a".repeat(255)))
        assertFalse(validTransferFileName("a".repeat(256)))
        assertTrue(validTransferFileName("\u00e9".repeat(127)))
        assertFalse(validTransferFileName("\u00e9".repeat(128)))
        assertFalse(validTransferFileName("bad\uD800name"))
        assertFalse(validTransferFileName("bad\uDC00name"))
    }

    @Test fun wireOfferRejectsAmbiguousJsonAndNonIntegerSizes() {
        val valid = goldens().getString("offer_json")
        val invalid = listOf(
            valid.replace("\"size\":3", "\"size\":3,\"size\":4"),
            valid.replace("\"size\":3", "\"\\u0073ize\":3,\"size\":3"),
            valid.dropLast(1) + ",\"other\":true}",
            valid + " {}", valid + " trailing",
            valid.replace("\"size\":3", "\"size\":\"3\""),
            valid.replace("\"size\":3", "\"size\":3.0"),
            valid.replace("\"size\":3", "\"size\":3e0"),
            valid.replace("\"size\":3", "\"size\":-1"),
            valid.replace("\"size\":3", "\"size\":null"),
            valid.replace("\"size\":3", "\"size\":true"),
            valid.replace("\"size\":3,", ""),
            valid.replace("\"size\":3", "\"size\":9223372036854775808"),
            valid.replace("\"size\":3", "size:3"),
            valid.replace("\"file_name\":\"report.txt\"", "\"file_name\":false"),
        )
        for (wire in invalid) rejects { TransferOffer.fromMetadata(JSONObject().put(OFFER_METADATA_KEY, wire)) }
        rejects { TransferOffer.fromMetadata(JSONObject().put(OFFER_METADATA_KEY, " ".repeat(2049))) }
        rejects { TransferOffer.fromJson(offer().toJson().put("size", true)) }
        rejects { TransferOffer.fromJson(offer().toJson().put("extra", 1)) }
        assertEquals(Long.MAX_VALUE, TransferOffer.fromMetadata(JSONObject().put(OFFER_METADATA_KEY,
            valid.replace("\"size\":3", "\"size\":9223372036854775807"))).size)
    }

    @Test fun checkpointNamespaceBindsEveryPeerAndImmutableOfferField() {
        val original = binding()
        assertEquals(original, TransferBinding.fromJson(original.toJson()))
        assertEquals(original.storageKey(), TransferBinding.fromJson(original.toJson()).storageKey())
        val changed = listOf(
            original.copy(appId = "com.smallthingz.centeral.files"),
            original.copy(localAccount = "44".repeat(32)),
            original.copy(peerAccount = "44".repeat(32)),
            original.copy(peerDevice = "44".repeat(32)),
            original.copy(offer = original.offer.copy(id = "55".repeat(16))),
            original.copy(offer = original.offer.copy(fileName = "other.txt")),
            original.copy(offer = original.offer.copy(size = 4)),
            original.copy(offer = original.offer.copy(sha256 = "66".repeat(32))),
        )
        changed.forEach {
            assertNotEquals(original, it)
            assertNotEquals(original.storageKey(), it.storageKey())
        }
        assertEquals(changed.size, changed.map { it.storageKey() }.distinct().size)
        rejects { TransferBinding.fromJson(original.toJson().put("peer_device", "33".repeat(31))) }
        rejects { TransferBinding.fromJson(original.toJson().put("unexpected", true)) }
        rejects { TransferOffer(original.offer.id.uppercase(), "report.txt", 3, original.offer.sha256.uppercase()) }
    }
}
