package com.smallthingz.centeralsync

import android.app.Application
import java.io.File
import java.nio.ByteBuffer
import java.nio.charset.CodingErrorAction
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Assume.assumeTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [28, 35], application = Application::class, manifest = Config.NONE)
class LogReplayTest {
    companion object {
        @JvmStatic fun main(args: Array<String>) {
            require(args.isEmpty())
            require(System.getenv("R79_LOG_IMPL") != null)
            LogReplayTest().replayWorkload()
        }
    }

    private fun entry(index: Int = 0): Entry {
        val hash = index.toString(16).padStart(64, '0')
        return when (index % 4) {
            0 -> Entry(hash, 3, 123, false, "ab-12", 1, "$hash-$CHUNK_SIZE")
            1 -> Entry(hash, 32_769, Long.MAX_VALUE, false, "cd-34", 2, "$hash-$CHUNK_SIZE")
            2 -> Entry(hash, 7, 456, false, "ab-12", 1)
            else -> Entry("", 0, 789, true, "cd-34", 0)
        }
    }

    private fun fields(value: Entry = entry()) = manifestJson(mapOf("item.bin" to value))
        .getJSONObject("entries").getJSONObject("item.bin")

    private fun record(value: JSONObject, path: String = "資料/école-😀.bin") =
        JSONObject().put("path", path).put("entry", value).toString().toByteArray(Charsets.UTF_8)

    private fun assertLegacy(bytes: ByteArray) {
        val expected = runCatching { legacyParseLogRecord(bytes) }
        val actual = runCatching { parseLogRecord(bytes) }
        if (expected.isSuccess) {
            assertEquals(expected.getOrThrow(), actual.getOrThrow())
        } else {
            assertTrue("Expected failure ${expected.exceptionOrNull()}", actual.isFailure)
            assertEquals(expected.exceptionOrNull()!!::class.java, actual.exceptionOrNull()!!::class.java)
            assertEquals(expected.exceptionOrNull()!!.message, actual.exceptionOrNull()!!.message)
        }
    }

    @Test fun scalarRecordsPreserveLayoutsOptionalFieldsAndFieldOrder() {
        for (index in 0..3) {
            val value = entry(index)
            val json = fields(value)
            assertLegacy(record(json))
            val reversed = JSONObject()
            json.keys().asSequence().toList().reversed().forEach { reversed.put(it, json.get(it)) }
            assertLegacy(record(reversed))
            assertEquals("資料/école-😀.bin" to value, parseLogRecord(record(reversed)))
        }
        val legacy = fields(entry(2))
        legacy.remove("chunks")
        assertLegacy(record(legacy))
        legacy.put("object_key", JSONObject.NULL)
        assertLegacy(record(legacy))
        assertEquals(entry(2), parseLogRecord(record(legacy)).second)
        for (value in listOf<Any>("extra", true, 7, Long.MAX_VALUE, JSONObject.NULL)) {
            assertLegacy(record(fields().put("extension", value)))
        }
    }

    @Test fun decimalRecordsKeepHistoricalNormalizationWithoutWeakeningManifestReads() {
        val raw = record(fields()).toString(Charsets.UTF_8)
        for ((field, token, replacement) in listOf(
            Triple("size", "3", "3.0"), Triple("size", "3", "3e0"),
            Triple("modified_ms", "123", "123.0"), Triple("modified_ms", "123", "-0.0"),
            Triple("chunks", "1", "1.0"), Triple("chunks", "1", "1e0"),
            Triple("size", "3", "3.5"), Triple("chunks", "1", "1.5"),
            Triple("modified_ms", "123", "1e18"),
        )) {
            val text = raw.replace("\"$field\":$token", "\"$field\":$replacement")
            assertNotEquals(raw, text)
            assertLegacy(text.toByteArray(Charsets.UTF_8))
        }
        val manifest = manifestText(mapOf("item.bin" to entry())).replace("\"size\":3", "\"size\":3.0")
        assertThrows(IllegalArgumentException::class.java) { parseManifest(manifest) }
    }

    @Test fun structuredExtensionsKeepHistoricalDecodeBehavior() {
        val extensions = listOf<Any>(JSONObject().put("count", 1.0),
            JSONArray().put(1.0).put(JSONObject.NULL).put(JSONObject().put("note", "é/😀")))
        for (extension in extensions) assertLegacy(record(fields().put("extension", extension)))
        // These are ignored fields, but their decimal normalization still uses the old codec.
        val raw = record(fields().put("extension", 7)).toString(Charsets.UTF_8)
        assertLegacy(raw.replace("\"extension\":7", "\"extension\":7.0").toByteArray(Charsets.UTF_8))
        for (path in listOf("item.bin", "")) {
            val nested = record(fields().put("extension", JSONArray().put(7)), path).toString(Charsets.UTF_8)
            val changed = nested.replace("\"extension\":[7]", "\"extension\":[1e309]")
            assertNotEquals(nested, changed)
            val bytes = changed.toByteArray(Charsets.UTF_8)
            assertTrue(runCatching { legacyParseLogRecord(bytes) }.isFailure)
            assertLegacy(bytes)
        }
    }

    @Test fun invalidMetadataPreservesFailuresAndFirstFieldPrecedence() {
        for ((name, value) in listOf("content_hash" to 0, "size" to "3", "modified_ms" to -1,
            "deleted" to "false", "origin" to 12, "chunks" to "1", "object_key" to 12)) {
            assertLegacy(record(fields().put(name, value)))
        }
        for (name in listOf("content_hash", "size", "modified_ms", "deleted", "origin")) {
            val json = fields()
            json.remove(name)
            assertLegacy(record(json))
        }
        assertLegacy(record(fields().put("content_hash", 0).put("size", "3")))
        assertLegacy(record(fields().put("size", -1).put("origin", 12)))
        assertLegacy(record(fields().put("chunks", Int.MAX_VALUE.toLong() + 1)))
        assertLegacy(record(fields().put("chunks", JSONObject.NULL)))
        assertLegacy(record(fields().put("size", JSONObject.NULL)))
        assertLegacy(JSONObject().put("path", "").put("entry", "missing metadata").toString()
            .toByteArray(Charsets.UTF_8))
        assertLegacy(record(fields().put("content_hash", 0), path = ""))
    }

    @Test fun pagedReplayKeepsNewestEntriesTombstonesAndBaseline() = kotlinx.coroutines.runBlocking {
        val initial = linkedMapOf("kept.bin" to entry(0), "changed.bin" to entry(2))
        val changed = entry(0).copy(modifiedMs = 500)
        val records = listOf(logRecord("changed.bin", changed),
            logRecord("changed.bin", entry(2)), logRecord("deleted.bin", entry(3)),
            logRecord("資料/école-😀.bin", entry(1)))
        val before = initial.toMap()
        val expected = initial.toMutableMap()
        for (bytes in records) {
            val (path, value) = legacyParseLogRecord(bytes)
            expected[path] = newest(value, expected[path])!!
        }
        var calls = 0
        val actual = readRemoteEntryLog(initial, { offset ->
            calls++
            records.drop(offset.toInt()).take(2)
        }, { 0L })
        assertEquals(3, calls)
        assertEquals(expected, actual)
        assertEquals(expected.keys.toList(), actual.keys.toList())
        assertEquals(before, initial)
    }

    @Test @Config(sdk = [35])
    fun replayWorkload() {
        val selection = System.getenv("R79_LOG_IMPL")
        assumeTrue("opt in with R79_LOG_IMPL=legacy|candidate", selection != null)
        val decode: (ByteArray) -> Pair<String, Entry> = when (selection) {
            "legacy" -> ::legacyParseLogRecord
            "candidate" -> ::parseLogRecord
            else -> error("Unknown log decoder")
        }
        val count = System.getenv("R79_LOG_ENTRIES")?.toInt() ?: 32_000
        val warmups = System.getenv("R79_LOG_WARMUPS")?.toInt() ?: 0
        require(count > 0 && warmups >= 0)
        val expected = linkedMapOf<String, Entry>()
        val records = ArrayList<ByteArray>()
        for (index in 0 until count) {
            val path = "documents/資料/group-${index % 16}/item-${index.toString().padStart(12, '0')}.bin"
            val value = entry(index)
            expected[path] = value
            records.add(logRecord(path, value))
            if (index % 8 == 0) {
                val newer = value.copy(modifiedMs = value.modifiedMs + 1)
                expected[path] = newer
                records.add(logRecord(path, newer))
                records.add(logRecord(path, value))
            }
        }
        fun replay(): Map<String, Entry> {
            val result = mutableMapOf<String, Entry>()
            for (bytes in records) {
                val (path, value) = decode(bytes)
                result[path] = newest(value, result[path])!!
            }
            validateManifest(result)
            return result
        }
        repeat(warmups) { assertEquals(expected, replay()) }
        val thread = Class.forName("java.lang.management.ManagementFactory")
            .getMethod("getThreadMXBean").invoke(null)
        val allocationApi = Class.forName("com.sun.management.ThreadMXBean")
        check(allocationApi.getMethod("isThreadAllocatedMemorySupported").invoke(thread) == true)
        check(allocationApi.getMethod("isThreadAllocatedMemoryEnabled").invoke(thread) == true)
        val allocation = allocationApi.getMethod("getThreadAllocatedBytes", java.lang.Long.TYPE)
        val cpuApi = Class.forName("java.lang.management.ThreadMXBean")
        check(cpuApi.getMethod("isCurrentThreadCpuTimeSupported").invoke(thread) == true)
        check(cpuApi.getMethod("isThreadCpuTimeEnabled").invoke(thread) == true)
        val cpu = cpuApi.getMethod("getCurrentThreadCpuTime")
        val id = Thread.currentThread().id
        allocation.invoke(thread, id)
        cpu.invoke(thread)
        val allocatedBefore = allocation.invoke(thread, id) as Long
        val cpuBefore = cpu.invoke(thread) as Long
        val started = System.nanoTime()
        val actual = replay()
        val elapsed = System.nanoTime() - started
        val cpuAfter = cpu.invoke(thread) as Long
        val allocatedAfter = allocation.invoke(thread, id) as Long
        check(cpuBefore >= 0 && cpuAfter >= cpuBefore)
        check(allocatedBefore >= 0 && allocatedAfter >= allocatedBefore)
        val cpuUsed = cpuAfter - cpuBefore
        val allocated = allocatedAfter - allocatedBefore
        val highWater = File("/proc/self/status").useLines { lines -> lines.first { it.startsWith("VmHWM:") } }
        assertEquals(expected, actual)
        assertEquals(expected.keys.toList(), actual.keys.toList())
        val source = JSONObject::class.java.protectionDomain.codeSource.location
        println("impl=$selection entries=$count records=${records.size} warmups=$warmups " +
            "elapsed_ns=$elapsed thread_cpu_ns=$cpuUsed thread_allocated_bytes=$allocated " +
            "json_source=$source $highWater")
    }

    // Frozen pre-R79 reader. Keep the synthetic manifest and full second parse as the oracle.
    private fun legacyParseLogRecord(record: ByteArray): Pair<String, Entry> {
        require(record.size <= 16 * 1024) { "Sync log record exceeds the transfer limit" }
        val text = Charsets.UTF_8.newDecoder().onMalformedInput(CodingErrorAction.REPORT)
            .onUnmappableCharacter(CodingErrorAction.REPORT).decode(ByteBuffer.wrap(record)).toString()
        val json = JSONObject(text)
        val path = legacyString(json, "path")
        val encoded = JSONObject().put("entries", JSONObject().put(path, json.getJSONObject("entry"))).toString()
        val document = JSONObject(encoded)
        require(document.has("entries") || document.length() == 0) { "Manifest entries are missing" }
        val root = if (document.has("entries")) document.getJSONObject("entries") else JSONObject()
        val entries = root.keys().asSequence().associateWith { key ->
            validatePath(key)
            val entry = root.getJSONObject(key)
            val parsed = Entry(legacyString(entry, "content_hash"), legacyLong(entry, "size"),
                legacyLong(entry, "modified_ms"),
                entry.get("deleted").let { require(it is Boolean) { "Invalid manifest deleted flag" }; it },
                legacyString(entry, "origin"),
                (if (entry.has("chunks")) legacyLong(entry, "chunks") else 1L).let {
                    require(it in 0..Int.MAX_VALUE.toLong()) { "Invalid manifest chunk count" }; it.toInt()
                },
                if (entry.has("object_key") && !entry.isNull("object_key")) legacyString(entry, "object_key") else null)
            validateEntry(parsed)
            parsed
        }.also { validateManifest(it) }
        return path to entries.getValue(path)
    }

    private fun legacyString(json: JSONObject, name: String): String = json.get(name).let {
        require(it is String) { "Invalid manifest string: $name" }; it
    }

    private fun legacyLong(json: JSONObject, name: String): Long = json.get(name).let {
        require(it is Long || it is Int) { "Invalid manifest integer: $name" }; (it as Number).toLong()
    }
}
