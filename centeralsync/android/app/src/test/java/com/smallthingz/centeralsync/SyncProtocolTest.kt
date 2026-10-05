package com.smallthingz.centeralsync

import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import java.io.InputStream

class SyncProtocolTest {
    private val hash = "a".repeat(64)
    private val origin = "0123456789abcdef0123456789abcdef"
    private fun live(size: Long = 32_769, chunkSize: Int = CHUNK_SIZE) =
        Entry(hash, size, 123, false, origin, chunkCount(size, chunkSize), "$hash-$chunkSize")

    @Test fun roundTripKeepsImmutableLayoutAndLegacyReads() {
        val current = live()
        val legacy = current.copy(chunks = 1, objectKey = null)
        val entries = mapOf("folder/new.bin" to current, "legacy.bin" to legacy)
        assertEquals(entries, parseManifest(manifestJson(entries).toString()))
        assertEquals(".centeralsync/objects/$hash-32768/00000001", chunkPath("folder/new.bin", current, 1))
        assertEquals(".centeralsync/objects/${sha256("legacy.bin".toByteArray())}/00000000", chunkPath("legacy.bin", legacy, 0))
    }

    @Test fun equalContentWithDifferentChunkLayoutsHasDifferentObjects() {
        val android = live()
        val desktop = live(chunkSize = 512 * 1024)
        validateEntry(android)
        validateEntry(desktop)
        assertNotEquals(chunkPath("same.bin", android, 0), chunkPath("same.bin", desktop, 0))
        assertEquals(chunkPath("same.bin", android, 0), chunkPath("renamed.bin", android, 0))
        assertTrue(sameContent(android, desktop))
        assertFalse(sameContent(android, null))
        assertFalse(sameContent(android, desktop.copy(size = desktop.size + 1)))
    }

    @Test fun rejectsUnportableAndReservedPaths() {
        val paths = listOf("", "/abs", "a/", "a//b", "../x", "a/./b", "a/../b", "a\\b", "C:x",
            "a\u0000b", "a\nb", ".centeralsync/x", "a/.CENTERALSYNC-stage-id", "a.", "a ", "CON.txt", "com1",
            "a?b", "a*b", "a<b", "a>b", "a|b", "a\"b", "a\uD800b", "a\u0085b")
        paths.forEach { path -> assertThrows("Accepted $path", IllegalArgumentException::class.java) { validatePath(path) } }
        validatePath("folder/normal name.txt")
    }

    @Test fun rejectsUnsafeAndUppercaseSetIds() {
        assertTrue(validSetId("a".repeat(32)))
        listOf("../config", "A".repeat(32), "a".repeat(31), "a".repeat(33), "g".repeat(32)).forEach {
            assertFalse(validSetId(it))
        }
    }

    @Test fun rejectsWholeManifestWhenAnyEntryIsUnsafe() {
        val entries = JSONObject().put("safe.bin", manifestJson(mapOf("safe.bin" to live())).getJSONObject("entries").getJSONObject("safe.bin"))
        entries.put("../escape", entries.getJSONObject("safe.bin"))
        assertThrows(IllegalArgumentException::class.java) { parseManifest(JSONObject().put("entries", entries).toString()) }
    }

    @Test fun malformedMetadataNeverBecomesAValidEmptyManifest() {
        assertThrows(IllegalArgumentException::class.java) { parseManifest("{\"other\":[]}") }
        assertThrows(Exception::class.java) { parseManifest("{\"entries\":null}") }
        val base = manifestJson(mapOf("x.bin" to live())).getJSONObject("entries").getJSONObject("x.bin")
        for ((field, value) in listOf("size" to "32769", "size" to 32769.5, "chunks" to "2", "deleted" to "false", "content_hash" to 0)) {
            val malformed = JSONObject(base.toString()).put(field, value)
            assertThrows(IllegalArgumentException::class.java) {
                parseManifest(JSONObject().put("entries", JSONObject().put("x.bin", malformed)).toString())
            }
        }
    }

    @Test fun rejectsInconsistentContentIdentityAndChunkCounts() {
        listOf(live().copy(objectKey = "${"b".repeat(64)}-32768"), live().copy(objectKey = "$hash-16384"),
            live().copy(chunks = 1), live().copy(size = -1), live().copy(hash = "A".repeat(64)),
            live().copy(origin = "not-an-origin"), live().copy(modifiedMs = -1)).forEach {
            assertThrows(IllegalArgumentException::class.java) { validateEntry(it) }
        }
    }

    @Test fun emptyFilesStillHaveOneReadableChunk() {
        val empty = live(size = 0)
        assertEquals(1, empty.chunks)
        validateEntry(empty)
        assertThrows(IllegalArgumentException::class.java) { validateEntry(empty.copy(chunks = 0)) }
    }

    @Test fun tombstonesCannotReferenceOrDeleteContentObjects() {
        val tombstone = Entry("", 0, 123, true, origin, 0)
        validateEntry(tombstone)
        assertEquals(tombstone, parseManifest(manifestJson(mapOf("deleted.bin" to tombstone)).toString())["deleted.bin"])
        assertThrows(IllegalArgumentException::class.java) { validateEntry(tombstone.copy(objectKey = "$hash-32768")) }
        assertThrows(IllegalArgumentException::class.java) { chunkPath("deleted.bin", tombstone, 0) }
    }

    @Test fun chunkCountsRejectOverflow() {
        assertEquals(2, chunkCount(32_769, CHUNK_SIZE))
        assertThrows(IllegalArgumentException::class.java) { chunkCount(Long.MAX_VALUE, CHUNK_SIZE) }
    }

    @Test fun byteArraysRejectOutOfRangeAndCoercedValues() {
        assertArrayEquals(byteArrayOf(0, -1), JSONArray().put(0).put(255).bytes())
        listOf(-1, 256, "1", 1.5).forEach {
            assertThrows(IllegalArgumentException::class.java) { JSONArray().put(it).bytes() }
        }
        assertArrayEquals(ByteArray(256) { it.toByte() }, ByteArray(256) { it.toByte() }.json().bytes())
    }

    @Test fun logEntriesRoundTripAndRejectMalformedOrOversizedRecords() {
        val entry = live()
        assertEquals("nested/file.bin" to entry, parseLogRecord(logRecord("nested/file.bin", entry)))
        assertThrows(Exception::class.java) { parseLogRecord(byteArrayOf(0xff.toByte())) }
        assertThrows(IllegalArgumentException::class.java) { parseLogRecord(ByteArray(16 * 1024 + 1)) }
        assertThrows(IllegalArgumentException::class.java) { logRecord("a".repeat(4097), entry) }
    }

    @Test fun logReductionIsIndependentOfRecordOrderAndPreservesDisjointPaths() {
        val immutable = live()
        val legacy = immutable.copy(chunks = 1, objectKey = null)
        assertEquals(immutable, newest(immutable, legacy))
        assertEquals(immutable, newest(legacy, immutable))
        val a = logRecord("a.bin", immutable)
        val b = logRecord("b.bin", immutable.copy(hash = "b".repeat(64), objectKey = "${"b".repeat(64)}-$CHUNK_SIZE"))
        fun reduce(records: List<ByteArray>): Map<String, Entry> {
            val result = mutableMapOf("a.bin" to legacy)
            records.forEach { val (path, entry) = parseLogRecord(it); result[path] = newest(result[path], entry)!! }
            return result
        }
        assertEquals(reduce(listOf(a, b)), reduce(listOf(b, a)))
        assertEquals(2, reduce(listOf(a, b)).size)
        assertEquals(immutable, reduce(listOf(a, b))["a.bin"])
    }

    @Test fun rejectsCaseAliasesAndLiveFileAncestorsButAllowsTombstoneAncestors() {
        assertThrows(IllegalArgumentException::class.java) { manifestJson(mapOf("a.bin" to live(), "A.bin" to live())) }
        assertThrows(IllegalArgumentException::class.java) { manifestJson(mapOf("a" to live(), "a/b.bin" to live())) }
        val entries = mapOf("a" to Entry("", 0, 123, true, origin, 0), "a/b.bin" to live())
        assertEquals(entries, parseManifest(manifestJson(entries).toString()))
        assertThrows(IllegalArgumentException::class.java) {
            manifestJson(mapOf("caf\u00e9.txt" to live(), "cafe\u0301.txt" to live()))
        }
        validatePath("caf\u00e9.txt")
        validatePath("cafe\u0301.txt")
    }

    @Test fun changedTimestampAdvancesBeyondPreviousRevisionAndRejectsOverflow() {
        assertEquals(124L, nextTimestamp(123))
        assertThrows(IllegalArgumentException::class.java) { nextTimestamp(Long.MAX_VALUE) }
    }

    @Test fun fingerprintReadsLargeStreamsWithBoundedBuffers() {
        val total = 4L * 1024 * 1024 + 1
        val input = object : InputStream() {
            var remaining = total
            override fun read(): Int = if (remaining-- > 0) 7 else -1
            override fun read(bytes: ByteArray, offset: Int, length: Int): Int {
                assertTrue("File fingerprint allocated an unbounded buffer", length <= CHUNK_SIZE)
                if (remaining == 0L) return -1
                val count = minOf(length.toLong(), remaining).toInt()
                bytes.fill(7, offset, offset + count)
                remaining -= count
                return count
            }
        }
        val result = fingerprint(input)
        assertEquals(total, result.size)
        assertEquals(sha256(ByteArray(total.toInt()) { 7 }), result.hash)
    }
}
