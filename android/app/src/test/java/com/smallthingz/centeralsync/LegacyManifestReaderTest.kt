package com.smallthingz.centeralsync

import android.app.Application
import android.util.MalformedJsonException
import java.io.ByteArrayInputStream
import java.io.EOFException
import java.io.IOException
import java.io.InputStreamReader
import java.io.Reader
import java.io.StringReader
import java.nio.charset.CodingErrorAction
import java.nio.charset.MalformedInputException
import kotlinx.coroutines.CancellationException
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [28, 35], application = Application::class, manifest = Config.NONE)
class LegacyManifestReaderTest {
    private val hash = "a".repeat(64)

    private fun fields(contentHash: String = JSONObject.quote(hash), size: String = "0",
        modified: String = "1", deleted: String = "false", origin: String = "\"ab-12\"",
        chunks: String? = "1", objectKey: String? = null): String {
        val values = mutableListOf("\"content_hash\":$contentHash", "\"size\":$size",
            "\"modified_ms\":$modified", "\"deleted\":$deleted", "\"origin\":$origin")
        chunks?.let { values += "\"chunks\":$it" }
        objectKey?.let { values += "\"object_key\":$it" }
        return values.joinToString(",", "{", "}")
    }

    private fun manifest(entry: String = fields(), path: String = "item.bin") =
        "{\"entries\":{${JSONObject.quote(path)}:$entry}}"

    private fun rows(vararg entries: Pair<String, String>) = entries.joinToString(",", "{\"entries\":{", "}}") {
        "${JSONObject.quote(it.first)}:${it.second}"
    }

    // The unchanged String parser is the oracle, including platform JSONObject behavior.
    private fun assertLegacy(text: String, expectedOpens: Int, label: String = "legacy manifest") {
        val expected = runCatching { parseManifest(text) }
        val readers = CountingReaders { StringReader(text) }
        val actual = runCatching { readLegacyManifestSnapshot(readers::open) }
        val context = "$label; input=${JSONObject.quote(text)}"
        assertOutcome(expected, actual, context)
        readers.assertClosed(expectedOpens, context)
        assertOutcome(expected, runCatching { parseStoredManifest(text) }, "$context; stored String")
    }

    private fun assertOutcome(expected: Result<Map<String, Entry>>, actual: Result<Map<String, Entry>>, label: String) {
        assertEquals("$label; expected=${expected.exceptionOrNull()}; actual=${actual.exceptionOrNull()}",
            expected.isSuccess, actual.isSuccess)
        if (expected.isSuccess) {
            assertEquals("$label; entries", expected.getOrThrow(), actual.getOrThrow())
            assertEquals("$label; ordered paths", expected.getOrThrow().keys.toList(), actual.getOrThrow().keys.toList())
        } else {
            assertEquals("$label; failure class", expected.exceptionOrNull()!!::class.java, actual.exceptionOrNull()!!::class.java)
            assertEquals("$label; failure message", expected.exceptionOrNull()!!.message, actual.exceptionOrNull()!!.message)
        }
    }

    @Test fun canonicalEntriesKeepDefaultsUnicodeLongsAndOrderWithoutReopening() {
        val values = listOf(fields(), fields(chunks = null), fields(objectKey = "null"),
            fields(size = "32769", chunks = "2", objectKey = JSONObject.quote("$hash-$CHUNK_SIZE")),
            fields(size = (524288L * Int.MAX_VALUE).toString(), modified = Long.MAX_VALUE.toString(),
                chunks = Int.MAX_VALUE.toString()),
            fields(contentHash = "\"\"", deleted = "true", chunks = "0"), fields(modified = "0"))
        for (value in values) assertLegacy(manifest(value), 1)
        val original = JSONObject(fields(objectKey = JSONObject.quote("$hash-$CHUNK_SIZE")))
        val reversed = JSONObject()
        original.keys().asSequence().toList().reversed().forEach { reversed.put(it, original.get(it)) }
        for (text in listOf("{\"entries\":{}}", " \n${manifest()}\t ",
            manifest(reversed.toString()), rows("zeta.bin" to values[0], "資料/école-😀.bin" to values[1],
                "alpha.bin" to values[4], "gone.bin" to values[5]))) assertLegacy(text, 1)
        // An empty legacy root is accepted by the String parser, outside the entries fast path.
        assertLegacy("{}", 2)
    }

    @Test fun unknownFieldsReopenFromStartAndKeepLegacyValuesOrErrors() {
        for (value in listOf("\"extra\"", "true", "7", "null", "1.0", "1e309", "NaN", "Infinity",
            "{\"count\":1.0}", "[1.0,null,{\"note\":\"é/😀\"}]")) {
            assertLegacy(manifest(fields().dropLast(1) + ",\"extension\":$value}"), 2)
            assertLegacy("{\"extension\":$value,\"entries\":{\"item.bin\":${fields()}}}", 2)
            assertLegacy(manifest().dropLast(1) + ",\"extension\":$value}", 2)
        }
    }

    @Test fun duplicateFieldsPathsAndRootsKeepLegacyOverwriteAndFailureOrder() {
        val good = fields()
        val bad = fields(contentHash = "0")
        for (entry in listOf(good.dropLast(1) + ",\"size\":0}",
            "{\"size\":\"bad\"," + good.drop(1), good.dropLast(1) + ",\"size\":\"bad\"}")) {
            assertLegacy(manifest(entry), 2)
        }
        for ((first, second) in listOf(bad to good, good to bad, good to good)) {
            assertLegacy("{\"entries\":{\"item.bin\":$first,\"item.bin\":$second}}", 2)
            assertLegacy("{\"entries\":{\"item.bin\":$first},\"entries\":{\"item.bin\":$second}}", 2)
        }
        // Explicit null is still a present field: a second object_key must reopen the legacy parser.
        val objectKey = JSONObject.quote("$hash-$CHUNK_SIZE")
        for ((first, second) in listOf("null" to "null", "null" to objectKey, objectKey to "null")) {
            val duplicate = fields(objectKey = first).dropLast(1) + ",\"object_key\":$second}"
            assertLegacy(manifest(duplicate), 2, "duplicate object_key $first then $second")
        }
        assertLegacy("{\"entries\":null,\"entries\":{\"item.bin\":$good}}", 2)
        assertLegacy("{\"entries\":{\"../bad\":$bad},\"entries\":{\"item.bin\":$good}}", 2)
    }

    @Test fun numericSpellingsCoercionsAndOverflowKeepLegacyTypeFailures() {
        for (name in listOf("size", "modified_ms", "chunks")) {
            val token = if (name == "size") "0" else "1"
            for (replacement in listOf("$token.0", "${token}e0", "-$token.0", "+$token", "0$token",
                "0x$token", "\"$token\"", "true", "null", "9223372036854775808", "1e309", "-1")) {
                val text = manifest().replace("\"$name\":$token", "\"$name\":$replacement")
                assertNotEquals("$name=$replacement must change the fixture", manifest(), text)
                assertLegacy(text, 2, "$name=$replacement")
            }
        }
        val negativeZero = manifest().replace("\"size\":0", "\"size\":-0")
        assertNotEquals("negative zero must change the fixture", manifest(), negativeZero)
        assertLegacy(negativeZero, 2, "size=-0")
        // 4294967297 would narrow to 1, a valid count for this entry, if checked after toInt().
        for (chunks in listOf("2147483648", "4294967297")) {
            assertLegacy(manifest(fields(chunks = chunks)), 2, "out-of-range chunks=$chunks")
        }
    }

    @Test fun validationMissesKeepFieldEntryAndWholeManifestFailurePrecedence() {
        val good = fields()
        val invalid = listOf(fields(contentHash = "0", size = "\"wrong\""),
            fields(size = "-1", origin = "12"), fields(deleted = "\"false\""),
            fields(origin = "\"not-an-origin\""), fields(chunks = "null"),
            fields(objectKey = "12"), fields(objectKey = "\"wrong-object\""),
            fields(contentHash = "\"\"", deleted = "true", chunks = "0", size = "1"))
        for (entry in invalid) {
            assertLegacy(manifest(entry), 2)
            assertLegacy(manifest(entry, "../unsafe"), 2)
        }
        for (value in listOf("null", "{}", "[]")) {
            assertLegacy(manifest(fields(contentHash = value)), 2, "required content_hash=$value")
            assertLegacy(manifest(fields(origin = value)), 2, "required origin=$value")
        }
        // Missing chunks still defaults to 1, so a tombstone must fail the existing deleted-entry validator.
        assertLegacy(manifest(fields(contentHash = "\"\"", deleted = "true", chunks = null)), 2,
            "tombstone missing chunks must not acquire an inferred zero")
        for (name in listOf("content_hash", "size", "modified_ms", "deleted", "origin")) {
            val value = JSONObject(good).apply { remove(name) }.toString()
            assertLegacy(manifest(value), 2)
        }
        // API28 JsonReader.peek creates a plain IOException here, without any delegate I/O failure.
        for ((kind, scalar) in listOf("null" to "null", "string" to "\"not an object\"",
            "boolean" to "true", "number" to "7")) {
            assertLegacy(scalar, 2, "parser document-start $kind; no source IOException")
        }
        for (text in listOf("{\"extra\":1}", "[]",
            "{\"entries\":null}", "{\"entries\":[]}", manifest("null"), manifest("7"),
            rows("A.bin" to good, "a.bin" to good),
            rows("file" to good, "file/child.bin" to good),
            rows("Folder/a.bin" to good, "folder/b.bin" to good),
            rows("café.bin" to good, "cafe\u0301.bin" to good),
            rows("A.bin" to good, "a.bin" to good, "later.bin" to invalid[0]),
            rows("first.bin" to invalid[0], "second.bin" to invalid[1]),
            rows("first.bin" to invalid[1], "second.bin" to invalid[0]),
            manifest(good, "\uD800"))) assertLegacy(text, 2)
    }

    @Test fun lenientSyntaxTruncationAndTrailingInputKeepLegacyAcceptanceAndMessages() {
        val text = manifest()
        val fallbackInputs = listOf("block comment" to "/* old comment */$text",
            "single-quoted name" to text.replace("\"entries\"", "'entries'"),
            "unquoted name" to text.replace("\"entries\"", "entries"),
            "equals separator" to text.replace("\"entries\":", "\"entries\"="),
            "trailing text" to (text + " trailing"), "trailing object" to (text + "{}"),
            "trailing array" to (text + "[]"), "truncated root" to text.dropLast(1),
            "unfinished document start" to "{", "unfinished entry" to "{\"entries\":{\"item.bin\":")
        for ((label, changed) in fallbackInputs) {
            assertNotEquals("$label must change the fixture", text, changed)
            assertLegacy(changed, 2, label)
        }
        val semicolon = text.replace(",\"size\"", ";\"size\"")
        assertNotEquals("semicolon object separator must change the fixture", text, semicolon)
        // Pinned API28 and API35 nextInObject route ',' and ';' through the same branch,
        // without checkLenient. This spelling is admitted without weakening legacy parity.
        assertLegacy(semicolon, 1, "semicolon object separator accepted by API28/35")
    }

    @Test fun malformedUtf8TailKeepsDecodePrecedenceAfterValidJsonAndEarlyMiss() {
        for ((prefix, opens) in listOf(manifest() to 1,
            ("{\"extension\":true,\"entries\":{\"item.bin\":${fields()}}}") to 2,
            manifest(fields(contentHash = "0")) to 2)) {
            for (tail in listOf(byteArrayOf(0xff.toByte()), byteArrayOf(0xc3.toByte()))) {
                // Put the malformed tail beyond the first Reader fill, after an early MISS can occur.
                val bytes = (prefix + " ".repeat(12_000)).toByteArray(Charsets.UTF_8) + tail
                val expected = runCatching { parseManifest(utf8Reader(bytes).use { it.readText() }) }
                assertTrue(expected.exceptionOrNull() is MalformedInputException)
                val readers = CountingReaders { utf8Reader(bytes) }
                val actual = runCatching { readLegacyManifestSnapshot(readers::open) }
                val label = "UTF8 tail ${tail.toList()} after ${JSONObject.quote(prefix)}"
                assertOutcome(expected, actual, label)
                readers.assertClosed(opens, label)
            }
        }
    }

    @Test fun underlyingIoIncludingEofAndMalformedJsonNeverBecomesFallback() {
        val text = manifest()
        for (failure in listOf(IOException("source read"), EOFException("source EOF"),
            MalformedJsonException("source JSON-shaped IO"))) {
            for (position in listOf(8, text.length)) {
                val readers = CountingReaders { FaultReader(text, position, failure) }
                val actual = assertThrows(IOException::class.java) { readLegacyManifestSnapshot(readers::open) }
                val label = "source ${failure::class.java.name} at character $position"
                assertSame(label, failure, actual)
                readers.assertClosed(1, label)
            }
        }
        val openFailure = IOException("source open")
        val readers = CountingReaders { throw openFailure }
        assertSame(openFailure, assertThrows(IOException::class.java) { readLegacyManifestSnapshot(readers::open) })
        assertEquals(listOf(0), readers.closes)
    }

    @Test fun fallbackReadAndOpenIoPropagateWithoutAThirdAttempt() {
        val text = "{\"extension\":true,\"entries\":{}}"
        for (failOpen in listOf(false, true)) {
            val failure = EOFException("fallback source")
            val readers = CountingReaders { attempt ->
                if (attempt == 1) StringReader(text)
                else if (failOpen) throw failure else FaultReader(text, 8, failure)
            }
            assertSame(failure, assertThrows(IOException::class.java) { readLegacyManifestSnapshot(readers::open) })
            assertEquals(if (failOpen) listOf(1, 0) else listOf(1, 1), readers.closes)
        }
    }

    @Test fun closeIoAbortsSuccessOrMissWithoutRetryAndPreservesReadFailure() {
        for (text in listOf(manifest(), "{\"extension\":true,\"entries\":{}}")) {
            val close = IOException("owned close")
            val readers = CountingReaders { FaultReader(text, closeFailure = close) }
            assertSame(close, assertThrows(IOException::class.java) { readLegacyManifestSnapshot(readers::open) })
            readers.assertClosed(1)
        }
        val read = IOException("primary read")
        val close = IOException("secondary close")
        val readers = CountingReaders { FaultReader(manifest(), 8, read, close) }
        assertSame(read, assertThrows(IOException::class.java) { readLegacyManifestSnapshot(readers::open) })
        assertEquals(listOf(close), read.suppressed.toList())
        readers.assertClosed(1)
        val fallbackClose = IOException("fallback close")
        val fallback = CountingReaders { attempt ->
            FaultReader("{\"extension\":true,\"entries\":{}}", closeFailure = if (attempt == 2) fallbackClose else null)
        }
        assertSame(fallbackClose, assertThrows(IOException::class.java) { readLegacyManifestSnapshot(fallback::open) })
        fallback.assertClosed(2)
    }

    @Test fun cancellationStaysPrimaryWithCloseIoAndNeverReopens() {
        for (fromReader in listOf(false, true)) {
            val cancelled = CancellationException("cancel manifest read")
            val close = IOException("close while cancelled")
            var started = false
            val readers = CountingReaders {
                FaultReader(manifest(), 8, if (fromReader) cancelled else null, close) { started = true }
            }
            val actual = assertThrows(CancellationException::class.java) {
                readLegacyManifestSnapshot(readers::open) {
                    if (!fromReader && started) throw cancelled
                }
            }
            assertSame(cancelled, actual)
            assertEquals(listOf(close), cancelled.suppressed.toList())
            readers.assertClosed(1)
        }
    }

    private fun utf8Reader(bytes: ByteArray): Reader = InputStreamReader(ByteArrayInputStream(bytes),
        Charsets.UTF_8.newDecoder().onMalformedInput(CodingErrorAction.REPORT)
            .onUnmappableCharacter(CodingErrorAction.REPORT))

    private class CountingReaders(private val create: (Int) -> Reader) {
        val closes = mutableListOf<Int>()
        fun open(): Reader {
            val index = closes.size
            closes += 0
            val source = create(index + 1)
            return object : Reader() {
                override fun read(buffer: CharArray, offset: Int, length: Int) = source.read(buffer, offset, length)
                override fun close() { closes[index]++; source.close() }
            }
        }
        fun assertClosed(opens: Int, label: String = "reader lifecycle") = assertEquals(label, List(opens) { 1 }, closes)
    }

    private class FaultReader(private val text: String, private val failureAt: Int = text.length,
        private val readFailure: Throwable? = null, private val closeFailure: IOException? = null,
        private val onRead: () -> Unit = {}) : Reader() {
        private var position = 0
        override fun read(buffer: CharArray, offset: Int, length: Int): Int {
            if (length == 0) return 0
            onRead()
            if (readFailure != null && position >= failureAt) throw readFailure
            if (position == text.length) return -1
            val count = minOf(length, text.length - position,
                if (readFailure == null) text.length - position else failureAt - position)
            text.toCharArray(buffer, offset, position, position + count)
            position += count
            return count
        }
        override fun close() { closeFailure?.let { throw it } }
    }
}
