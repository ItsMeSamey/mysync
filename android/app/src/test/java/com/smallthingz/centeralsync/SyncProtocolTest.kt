package com.smallthingz.centeralsync

import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import java.io.InputStream
import java.util.Locale

class SyncProtocolTest {
    private val hash = "a".repeat(64)
    private val origin = "0123456789abcdef0123456789abcdef"
    private fun live(size: Long = 32_769, chunkSize: Int = CHUNK_SIZE) =
        Entry(hash, size, 123, false, origin, chunkCount(size, chunkSize), "$hash-$chunkSize")

    @Test fun sha256MatchesIndependentLiteralVectorsWithoutChangingInput() {
        // Literal SHA-256 vectors independently checked with Python hashlib.
        assertEquals("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            sha256(byteArrayOf()))
        assertEquals("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            sha256("abc".toByteArray(Charsets.UTF_8)))
        val allBytes = ByteArray(256) { it.toByte() }
        val unchanged = allBytes.copyOf()
        assertEquals("40aff2e9d2d8922e47afd4648e6967497158785fbd1da870e7110266bf944880",
            sha256(allBytes))
        assertArrayEquals(unchanged, allBytes)
        assertEquals("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            sha256("abc".toByteArray(Charsets.UTF_8)))
    }

    @Test fun legacyChunkPathMatchesPinnedUtf8IdentityAndEightDigitIndex() {
        val path = "caf\u00e9/\u8cc7\u6599-\uD83D\uDE00.bin"
        // Metadata only: 12,345,679 legacy 512KiB chunks; no payload allocation.
        val legacy = Entry(hash, 6_472_691_351_552L, 123, false, origin, 12_345_679)
        validateEntry(legacy)
        assertEquals(
            ".centeralsync/objects/621c87d7637c08de0cd1348687d01e7845b8928df7cfcb772c9d4ca6a9c36c39/12345678",
            chunkPath(path, legacy, 12_345_678))
        val keyed = legacy.copy(size = 404_543_209_472L, objectKey = "$hash-32768")
        validateEntry(keyed)
        val keyedPath =
            ".centeralsync/objects/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-32768/12345678"
        assertEquals(keyedPath, chunkPath(path, keyed, 12_345_678))
        assertEquals(keyedPath, chunkPath("renamed.bin", keyed, 12_345_678))
    }

    @Test fun sha256AndObjectPathsRemainAsciiUnderNonEnglishLocale() {
        val previous = Locale.getDefault()
        val previousDisplay = Locale.getDefault(Locale.Category.DISPLAY)
        val previousFormat = Locale.getDefault(Locale.Category.FORMAT)
        try {
            Locale.setDefault(Locale.forLanguageTag("ar-EG"))
            // Starts with a zero byte and includes high-bit bytes such as 8c/e5/bc.
            assertEquals("00328ce57bbc14b33bd6695bc8eb32cdf2fb5f3a7d89ec14a42825e15d39df60",
                sha256("286".toByteArray(Charsets.UTF_8)))
            assertEquals("40aff2e9d2d8922e47afd4648e6967497158785fbd1da870e7110266bf944880",
                sha256(ByteArray(256) { it.toByte() }))
            val path = "caf\u00e9/\u8cc7\u6599-\uD83D\uDE00.bin"
            val legacy = Entry(hash, 4_194_304L, 123, false, origin, 8)
            validateEntry(legacy)
            assertEquals(
                ".centeralsync/objects/621c87d7637c08de0cd1348687d01e7845b8928df7cfcb772c9d4ca6a9c36c39/00000007",
                chunkPath(path, legacy, 7))
            assertEquals(
                ".centeralsync/objects/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-32768/00000001",
                chunkPath(path, live(), 1))
        } finally {
            Locale.setDefault(previous)
            Locale.setDefault(Locale.Category.DISPLAY, previousDisplay)
            Locale.setDefault(Locale.Category.FORMAT, previousFormat)
        }
    }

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
            "COM\u00B9", "COM\u00B2", "COM\u00B3", "LPT\u00B9", "LPT\u00B2", "LPT\u00B3",
            "nested/com\u00B9.txt", "nested/lPt\u00B2.log",
            "a?b", "a*b", "a<b", "a>b", "a|b", "a\"b", "a\uD800b", "a\u0085b")
        paths.forEach { path -> assertThrows("Accepted $path", IllegalArgumentException::class.java) { validatePath(path) } }
        listOf("folder/normal name.txt", "COM0", "COM10", "LPT0", "LPT10",
            "COM\u2074", "LPT\u2074", "COM\u2074.txt", "LPT\u2074.txt", "COM\u00B9suffix",
            "folder/LPT\u00B2-note.txt", "folder/file\u00B9.txt").forEach(::validatePath)

        val portableComponents = listOf("a".repeat(255), "\u00e9".repeat(127) + "a",
            "\uD83D\uDE00".repeat(63) + "abc", "e\u0301".repeat(85))
        for (component in portableComponents) {
            for (path in listOf(component, "parent/$component", "$component/child.txt")) {
                validateLivePathLengths(mapOf(path to live()))
            }
        }
        validateLivePathLengths(mapOf("${"a".repeat(255)}/${"b".repeat(255)}" to live()))
        val oversizedComponents = listOf("a".repeat(256), "\u00e9".repeat(128),
            "\uD83D\uDE00".repeat(64), "e\u0301".repeat(85) + "a")
        for (component in oversizedComponents) {
            for (path in listOf(component, "parent/$component", "$component/child.txt")) {
                validatePath(path) // Historical structure remains valid; selected live output is stricter.
                val failure = assertThrows(IllegalArgumentException::class.java) {
                    validateLivePathLengths(mapOf(path to live()))
                }
                assertTrue(failure.message.orEmpty().contains(path))
                assertTrue(failure.message.orEmpty().contains("Shorten the name"))
                assertTrue(failure.message.orEmpty().contains("device where it was created"))
            }
        }
    }

    @Test fun livePathLengthsMatchEncodedComponentsAndReportFirstLiveFailure() {
        val file = live()
        val tombstone = Entry("", 0, 124, true, origin, 0)

        fun assertMatchesEncoder(entries: Map<String, Entry>) {
            val firstFailure = entries.entries.firstOrNull { (path, entry) ->
                !entry.deleted && !path.split('/').all { it.toByteArray(Charsets.UTF_8).size <= 255 }
            }
            if (firstFailure == null) {
                validateLivePathLengths(entries)
            } else {
                val path = firstFailure.key
                val failure = assertThrows(IllegalArgumentException::class.java) { validateLivePathLengths(entries) }
                assertEquals(IllegalArgumentException::class.java, failure.javaClass)
                assertEquals("This file or folder name is too long to sync across devices: $path. " +
                    "Shorten the name on the device where it was created, then retry.", failure.message)
            }
        }

        // Only the post-merge length check is under test. Empty components and unpaired
        // surrogates are intentional inputs here, irrespective of earlier path validation.
        val tokens = listOf("a", "\u00e9", "\u07ff", "\u0800", "\u754c", "\uD83D\uDE00", "\uD800", "\uDC00")
        val random = kotlin.random.Random(255)
        val fragments = tokens + List(12) { buildString { repeat(24) { append(tokens[random.nextInt(tokens.size)]) } } }
        for (fragment in fragments) {
            val padding = 255 - fragment.toByteArray(Charsets.UTF_8).size
            val component = "x".repeat(padding) + fragment
            val overlong = component + "x"
            val first = "z//$overlong/"
            val second = "a/$overlong/child"
            val historical = "old/$overlong"
            assertMatchesEncoder(linkedMapOf(historical to tombstone, "" to file, "/$fragment//$component/" to file))
            assertMatchesEncoder(linkedMapOf(historical to tombstone, first to file, second to file))
            assertMatchesEncoder(linkedMapOf(second to file, first to file))
        }

        val prefix = "x".repeat(254)
        assertMatchesEncoder(mapOf("$prefix\uD800/\uDC00$prefix" to file))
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

    @Test fun remoteLogBudgetRefusesPartialAndLateEofThenAllowsCompleteRetry() = kotlinx.coroutines.runBlocking {
        val initial = mapOf("kept.txt" to live(size = 1))
        val before = initial.toMap()
        val newestNote = live(size = 1).copy(modifiedMs = 200)
        val other = live(size = 1).copy(hash = "b".repeat(64), objectKey = "${"b".repeat(64)}-$CHUNK_SIZE")
        val records = listOf(
            logRecord("note.txt", newestNote),
            logRecord("note.txt", newestNote.copy(modifiedMs = 100)),
            logRecord("other.txt", other),
        )
        for (nonemptyAtDeadline in listOf(false, true)) {
            var elapsed = 0L
            var calls = 0
            val failure = try {
                readRemoteEntryLog(initial, { offset ->
                    assertEquals(calls.toLong(), offset)
                    check(calls < 2)
                    calls++
                    elapsed += 30_000_000_000L
                    if (offset == 0L || nonemptyAtDeadline) listOf(records[0]) else emptyList()
                }, { elapsed })
                null
            } catch (failure: IllegalStateException) { failure }
            assertTrue(failure?.message.orEmpty().contains("did not finish within 60 seconds"))
            assertEquals(2, calls)
            assertEquals(before, initial)
        }

        var calls = 0
        val expired = try {
            readRemoteEntryLog(initial, { calls++; emptyList() }, { REMOTE_LOG_READ_BUDGET_NANOS })
            null
        } catch (failure: IllegalStateException) { failure }
        assertNotNull(expired)
        assertEquals(0, calls)

        var elapsed = 0L
        val offsets = mutableListOf<Long>()
        val complete = readRemoteEntryLog(initial, { offset ->
            offsets += offset
            elapsed += 10_000_000_000L
            records.getOrNull(offset.toInt())?.let { listOf(it) } ?: emptyList()
        }, { elapsed })
        assertEquals(initial + mapOf("note.txt" to newestNote, "other.txt" to other), complete)
        assertEquals(listOf(0L, 1L, 2L, 3L), offsets)
        assertEquals(before, initial)

        for (invalid in listOf(ByteArray(16 * 1024 + 1), "{".toByteArray())) {
            var failed = false
            var reads = 0
            try {
                readRemoteEntryLog(initial, {
                    check(reads < 2)
                    if (reads++ == 0) listOf(invalid) else emptyList()
                }, { 0L })
            } catch (_: Exception) { failed = true }
            assertTrue(failed)
        }
        val denied = IllegalStateException("fixture permission denied")
        try {
            readRemoteEntryLog(initial, { throw denied }, { 0L })
            fail("A failed request must not return a partial view")
        } catch (failure: IllegalStateException) { assertSame(denied, failure) }
        val cancelled = kotlinx.coroutines.CancellationException("fixture cancelled")
        try {
            readRemoteEntryLog(initial, { throw cancelled }, { 0L })
            fail("Cancellation must propagate")
        } catch (failure: kotlinx.coroutines.CancellationException) { assertSame(cancelled, failure) }
        // EOF after cancellation must not publish a complete view. Keep the
        // return marker inside withContext: its own exit can also throw.
        val readJob = kotlinx.coroutines.Job()
        var cancelledReads = 0
        var returnedAfterCancellation = false
        var cancellationObserved = false
        try {
            kotlinx.coroutines.withContext(readJob) {
                readRemoteEntryLog(initial, {
                    cancelledReads++
                    readJob.cancel()
                    emptyList()
                }, { 0L })
                returnedAfterCancellation = true
            }
        } catch (_: kotlinx.coroutines.CancellationException) {
            cancellationObserved = true
        } finally {
            readJob.cancel()
        }
        assertTrue(cancellationObserved)
        assertEquals(1, cancelledReads)
        assertFalse("Cancelled EOF must not return a complete view", returnedAfterCancellation)
        assertEquals(before, initial)
    }

    @Test fun staleRemoteRevisionsCannotUndoAnAcceptedBaseline() {
        fun value(hashDigit: String, revision: Long, writer: String) =
            live(size = 1).copy(hash = hashDigit.repeat(64), modifiedMs = revision, origin = writer,
                objectKey = "${hashDigit.repeat(64)}-$CHUNK_SIZE")
        fun deleted(value: Entry) =
            value.copy(hash = "", size = 0, deleted = true, chunks = 0, objectKey = null)
        val accepted = value("b", 20, "b")
        val stale = value("a", 10, "a")
        for (saved in listOf(accepted, deleted(accepted))) {
            // An absent local file with an accepted tombstone keeps that logical candidate.
            for (oldRemote in listOf(stale, deleted(stale))) {
                validateEntry(saved)
                validateEntry(oldRemote)
                val (winner, conflict) = mergeEntry(saved, saved, oldRemote)
                assertEquals(saved, winner)
                assertFalse(conflict)
                assertTrue(sameContent(winner!!, saved))
                assertEquals(listOf("note.txt" to saved),
                    outgoingLogRecords(mapOf("note.txt" to winner), mapOf("note.txt" to oldRemote))
                        .map(::parseLogRecord))
            }
            assertEquals(saved to false, mergeEntry(saved, saved, saved))
            assertEquals(saved to false, mergeEntry(saved, saved, null))
        }
        for ((remote, advances) in listOf(
            value("c", 20, "a") to false,
            value("a", 20, "c") to true,
            value("a", 20, "b") to false,
            value("c", 20, "b") to true,
            value("a", 21, "a") to true,
        )) {
            validateEntry(remote)
            assertEquals((if (advances) remote else accepted) to false,
                mergeEntry(accepted, accepted, remote))
        }
        val newerDeletion = deleted(value("a", 21, "a"))
        assertEquals(newerDeletion to false, mergeEntry(accepted, accepted, newerDeletion))
        val edited = value("c", 22, "b")
        assertEquals(edited to false, mergeEntry(accepted, edited, stale))
        assertEquals(edited to true, mergeEntry(accepted, edited, value("a", 21, "c")))
        val newerRemote = value("a", 23, "a")
        assertEquals(newerRemote to true, mergeEntry(accepted, edited, newerRemote))
        assertEquals(newerRemote to false, mergeEntry(null, null, newerRemote))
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
        for ((left, right) in listOf("\u039F\u03A3" to "\u03BF\u03C3",
            "\u039F\u03A3" to "\u03BF\u03C3/child.txt")) {
            val aliases = mapOf(left to live(), right to live())
            assertThrows(IllegalArgumentException::class.java) { manifestJson(aliases) }
            val encoded = JSONObject()
            for ((path, entry) in aliases) {
                encoded.put(path, manifestJson(mapOf(path to entry)).getJSONObject("entries").getJSONObject(path))
            }
            assertThrows(IllegalArgumentException::class.java) {
                parseManifest(JSONObject().put("entries", encoded).toString())
            }
        }
        for (names in listOf(listOf("\u039F\u03A3"), listOf("\u03BF\u03C3"), listOf("\u03BF\u03C2"),
            listOf("\u00DF"), listOf("ss"), listOf("\u03BF\u03C2", "\u03BF\u03C3"),
            listOf("\u00DF", "ss"), listOf("strasse", "stra\u00DFe"))) {
            val distinct = names.associateWith { live() }
            assertEquals(distinct, parseManifest(manifestJson(distinct).toString()))
        }
    }

    @Test fun liveChildrenCannotChooseDifferentSpellingsForOneParentFolder() {
        for ((left, right) in listOf("Docs/a.txt" to "docs/b.txt",
            "Root/Docs/a.txt" to "Root/docs/b.txt", "Root/a.txt" to "root/Sub/b.txt",
            "caf\u00e9/a.txt" to "cafe\u0301/b.txt",
            "\u039F\u03A3/a.txt" to "\u03BF\u03C3/b.txt")) {
            val entries = mapOf(left to live(), right to live())
            assertThrows(IllegalArgumentException::class.java) { manifestJson(entries) }
            val encoded = JSONObject()
            for ((path, entry) in entries) {
                encoded.put(path, manifestJson(mapOf(path to entry)).getJSONObject("entries").getJSONObject(path))
            }
            assertThrows(IllegalArgumentException::class.java) {
                parseManifest(JSONObject().put("entries", encoded).toString())
            }
        }
    }

    @Test fun tombstoneParentsDoNotChooseTheSpellingOfLiveFolders() {
        val tombstone = Entry("", 0, 124, true, origin, 0)
        for (entries in listOf(
            mapOf("Docs/a.txt" to live(), "Docs/b.txt" to live()),
            mapOf("Docs/a.txt" to tombstone, "DOCS/sub/c.txt" to tombstone,
                "docs/a.txt" to live(), "docs/b.txt" to live()),
            mapOf("caf\u00e9/a.txt" to tombstone, "cafe\u0301/b.txt" to live()),
        )) {
            assertEquals(entries, parseManifest(manifestJson(entries).toString()))
        }
    }

    @Test fun caseAndNormalizationRenameTombstonesRoundTripWithoutLosingHistory() {
        val tombstone = Entry("", 0, 124, true, origin, 0)
        for ((oldName, newName) in listOf("Readme.txt" to "README.txt", "README.txt" to "Readme.txt",
            "caf\u00e9.txt" to "cafe\u0301.txt",
            "\u039F\u03A3" to "\u03BF\u03C3", "\u03BF\u03C3" to "\u039F\u03A3",
            "\u039F\u03A3/a" to "\u03BF\u03C3/a", "\u03BF\u03C3/a" to "\u039F\u03A3/a")) {
            val entries = mapOf(oldName to tombstone, newName to live().copy(modifiedMs = 124))
            assertEquals(entries, parseManifest(manifestJson(entries).toString()))
        }
        val history = mapOf("Readme.txt" to tombstone, "readme.txt" to tombstone, "README.txt" to live())
        assertEquals(history, parseManifest(manifestJson(history).toString()))
        val deletedHistory = history.mapValues { tombstone }
        assertEquals(deletedHistory, parseManifest(manifestJson(deletedHistory).toString()))

        val longComponent = "\u00e9".repeat(128)
        for (oldName in listOf(longComponent, "parent/$longComponent", "$longComponent/child.txt")) {
            val legacy = mapOf(oldName to live())
            assertEquals(legacy, parseManifest(manifestJson(legacy).toString()))
            assertEquals(oldName to live(), parseLogRecord(logRecord(oldName, live())))
            val repaired = mapOf(oldName to tombstone, "shortened.txt" to live().copy(modifiedMs = 124))
            validateLivePathLengths(repaired)
            assertEquals(repaired, parseManifest(manifestJson(repaired).toString()))
            val published = outgoingLogRecords(repaired, legacy).map(::parseLogRecord)
            assertEquals(listOf(oldName, "shortened.txt"), published.map { it.first })
            assertTrue(published.first().second.deleted)
            val deleted = mapOf(oldName to tombstone)
            validateLivePathLengths(deleted)
            assertEquals(deleted, parseManifest(manifestJson(deleted).toString()))
        }
    }

    @Test fun tombstoneAliasesDoNotPermitTwoSimultaneouslyLiveSpellings() {
        val tombstone = Entry("", 0, 124, true, origin, 0)
        val entries = mapOf("Readme.txt" to tombstone, "README.txt" to live(), "readme.txt" to live())
        assertThrows(IllegalArgumentException::class.java) { manifestJson(entries) }
        val encoded = manifestJson(entries - "readme.txt")
        val records = encoded.getJSONObject("entries")
        records.put("readme.txt", records.getJSONObject("README.txt"))
        assertThrows(IllegalArgumentException::class.java) { parseManifest(encoded.toString()) }
    }

    @Test fun interruptedCaseRenameLogPublicationNeverExposesTwoLiveAliases() {
        val prior = live()
        val tombstone = Entry("", 0, 124, true, origin, 0)
        val replacement = prior.copy(modifiedMs = 124)
        val remote = mapOf("Readme.txt" to prior, "unrelated.bin" to prior)
        // The destination sorts before the old name; publication must still delete first.
        val merged = linkedMapOf("README.txt" to replacement, "Readme.txt" to tombstone, "unrelated.bin" to prior)
        val records = outgoingLogRecords(merged, remote).map(::parseLogRecord)
        assertEquals(listOf("Readme.txt", "README.txt"), records.map { it.first })
        val observed = remote.toMutableMap()
        for ((path, entry) in records) {
            observed[path] = newest(observed[path], entry)!!
            validateManifest(observed)
            assertEquals(prior, observed["unrelated.bin"])
        }
        assertEquals(merged, observed)
        val interrupted = remote + ("Readme.txt" to tombstone)
        validateManifest(interrupted)
        assertEquals(listOf("README.txt" to replacement),
            outgoingLogRecords(merged, interrupted).map(::parseLogRecord))
        assertTrue(outgoingLogRecords(merged, observed).isEmpty())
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
