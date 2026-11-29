package com.smallthingz.centeralsync

import android.app.Application
import java.io.File
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Assume.assumeTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [28, 35], application = Application::class, manifest = Config.NONE)
class ManifestCodecTest {
    companion object {
        @JvmStatic fun main(args: Array<String>) {
            require(args.isEmpty()) { "Configure the workload through R75_MANIFEST_CODEC and R75_MANIFEST_ENTRIES" }
            require(System.getenv("R75_MANIFEST_CODEC") != null) { "Select legacy or candidate" }
            ManifestCodecTest().manifestTextWorkload()
        }
    }

    private val hash = "a".repeat(64)
    private val legacyChunkSize = 512 * 1024

    private fun live(size: Long = 32_769, chunkSize: Int? = CHUNK_SIZE,
        modifiedMs: Long = 123, contentHash: String = hash) = Entry(
        contentHash, size, modifiedMs, false, "ab-12", chunkCount(size, chunkSize ?: legacyChunkSize),
        chunkSize?.let { "$contentHash-$it" },
    )

    private fun deleted() = Entry("", 0, Long.MAX_VALUE, true, "cd-34", 0)

    @Test fun manifestTextMatchesLegacyPlatformBytesAndEntryTypes() {
        val entries = linkedMapOf(
            "zeta.bin" to live(),
            "資料/école-😀.txt" to live(chunkSize = null, modifiedMs = Long.MAX_VALUE - 1),
            "alpha.bin" to live(size = legacyChunkSize.toLong() * Int.MAX_VALUE,
                chunkSize = legacyChunkSize, modifiedMs = Long.MAX_VALUE),
            "empty.bin" to live(size = 0),
            "gone.bin" to deleted(),
        )
        val reversed = entries.entries.reversed().associateTo(linkedMapOf()) { it.toPair() }
        val cases = listOf(emptyMap(), mapOf("single.bin" to live(chunkSize = null)), entries, reversed)
        assertEquals("{\"entries\":{}}", manifestText(emptyMap()))
        for (input in cases) {
            val expected = legacyManifestJson(input).toString()
            val actual = manifestText(input)
            val structural = manifestJson(input)
            assertEquals(expected, actual)
            assertArrayEquals(expected.toByteArray(Charsets.UTF_8), actual.toByteArray(Charsets.UTF_8))
            assertEquals(expected, structural.toString())
            assertEquals(input, parseManifest(actual))
            assertEquals(input.keys.toList(), parseManifest(actual).keys.toList())
            val root = structural.getJSONObject("entries")
            assertEquals(input.keys.toList(), root.keys().asSequence().toList())
            for ((path, entry) in input) {
                val fields = root.getJSONObject(path)
                val names = listOf("content_hash", "size", "modified_ms", "deleted", "origin", "chunks") +
                    if (entry.objectKey == null) emptyList() else listOf("object_key")
                assertEquals(names, fields.keys().asSequence().toList())
                assertTrue(fields.get("content_hash") is String)
                assertTrue(fields.get("size") is Long)
                assertTrue(fields.get("modified_ms") is Long)
                assertTrue(fields.get("deleted") is Boolean)
                assertTrue(fields.get("origin") is String)
                assertTrue(fields.get("chunks") is Int)
                assertEquals(entry.objectKey != null, fields.has("object_key"))
                entry.objectKey?.let { assertEquals(it, fields.get("object_key")) }
            }
        }
    }

    @Test fun manifestEncodersPreserveMetadataFailureOrder() {
        val valid = live()
        val invalid = listOf(
            valid.copy(size = -1, hash = "short") to "Invalid manifest entry size or timestamp",
            valid.copy(modifiedMs = -1) to "Invalid manifest entry size or timestamp",
            valid.copy(hash = "short") to "Invalid manifest content hash",
            valid.copy(chunks = valid.chunks + 1) to "Manifest chunk count does not match size",
            deleted().copy(size = 1) to "Invalid deleted manifest entry",
        )
        val encoders: List<(Map<String, Entry>) -> String> = listOf(
            { legacyManifestJson(it).toString() }, { manifestJson(it).toString() }, ::manifestText,
        )
        for ((entry, message) in invalid) {
            for (encode in encoders) {
                val failure = assertThrows(IllegalArgumentException::class.java) {
                    encode(linkedMapOf("valid.txt" to valid, "invalid.txt" to entry))
                }
                assertEquals(message, failure.message)
            }
        }
        // Both paths are ordinary valid names; only metadata and insertion order differ.
        for (reverse in listOf(false, true)) {
            val rows = listOf("first.txt" to invalid[0].first, "second.txt" to invalid[3].first)
            val input = (if (reverse) rows.reversed() else rows).toMap(linkedMapOf())
            val message = invalid[if (reverse) 3 else 0].second
            for (encode in encoders) {
                val failure = assertThrows(IllegalArgumentException::class.java) { encode(input) }
                assertEquals(message, failure.message)
            }
        }
    }

    @Test @Config(sdk = [35])
    fun manifestTextWorkload() {
        // Also callable through main with the chosen Android-all JAR first, without a Runner.
        val selection = System.getenv("R75_MANIFEST_CODEC")
        assumeTrue("opt in with R75_MANIFEST_CODEC=legacy|candidate", selection != null)
        val encode: (Map<String, Entry>) -> String = when (selection) {
            "legacy" -> { entries -> legacyManifestJson(entries).toString() }
            "candidate" -> ::manifestText
            else -> error("R75_MANIFEST_CODEC must be legacy or candidate")
        }
        val count = System.getenv("R75_MANIFEST_ENTRIES")?.toInt() ?: 8_000
        require(count > 0)
        val entries = linkedMapOf<String, Entry>()
        for (index in count - 1 downTo 0) {
            val contentHash = index.toString(16).padStart(64, '0')
            val chunkSize = if (index % 4 == 0) legacyChunkSize else CHUNK_SIZE
            val entry = live(size = chunkSize + 73L + index % 4096, chunkSize = chunkSize,
                modifiedMs = Long.MAX_VALUE - index, contentHash = contentHash)
            entries["documents/item-${index.toString().padStart(12, '0')}.txt"] = entry
        }
        validateManifest(entries)
        entries.forEach { (path, entry) -> validatePath(path); validateEntry(entry) }
        // Optional host-JVM counters, reflected so Android's compile classpath needs no JDK modules.
        val thread = runCatching {
            Class.forName("java.lang.management.ManagementFactory").getMethod("getThreadMXBean").invoke(null)
        }.getOrNull()
        val allocation = runCatching {
            val api = Class.forName("com.sun.management.ThreadMXBean")
            check(api.getMethod("isThreadAllocatedMemorySupported").invoke(thread) == true)
            check(api.getMethod("isThreadAllocatedMemoryEnabled").invoke(thread) == true)
            api.getMethod("getThreadAllocatedBytes", java.lang.Long.TYPE)
        }.getOrNull()
        val cpuCounter = runCatching {
            val api = Class.forName("java.lang.management.ThreadMXBean")
            check(api.getMethod("isCurrentThreadCpuTimeSupported").invoke(thread) == true)
            check(api.getMethod("isThreadCpuTimeEnabled").invoke(thread) == true)
            api.getMethod("getCurrentThreadCpuTime")
        }.getOrNull()
        val threadId = Thread.currentThread().id
        // Initialize sampling accessors before measuring; neither encoder has run yet.
        allocation?.invoke(thread, threadId)
        cpuCounter?.invoke(thread)
        val allocatedBefore = (allocation?.invoke(thread, threadId) as? Long)?.takeIf { it >= 0 }
        val cpuBefore = (cpuCounter?.invoke(thread) as? Long)?.takeIf { it >= 0 }
        val started = System.nanoTime()
        val text = encode(entries)
        val elapsed = System.nanoTime() - started
        val cpuAfter = (cpuCounter?.invoke(thread) as? Long)?.takeIf { it >= 0 }
        val allocatedAfter = (allocation?.invoke(thread, threadId) as? Long)?.takeIf { it >= 0 }
        val cpu = if (cpuBefore != null && cpuAfter != null && cpuAfter >= cpuBefore) cpuAfter - cpuBefore else null
        val allocated = if (allocatedBefore != null && allocatedAfter != null && allocatedAfter >= allocatedBefore)
            allocatedAfter - allocatedBefore else null
        val highWater = File("/proc/self/status").readLines().firstOrNull { it.startsWith("VmHWM:") }

        // Keep decode, byte conversion and digest outside the measured encoder call.
        val decoded = parseManifest(text)
        assertEquals(entries, decoded)
        assertEquals(entries.keys.toList(), decoded.keys.toList())
        val bytes = text.toByteArray(Charsets.UTF_8)
        val jsonSource = JSONObject::class.java.protectionDomain?.codeSource?.location
        val stringerSource = org.json.JSONStringer::class.java.protectionDomain?.codeSource?.location
        check(jsonSource != null && jsonSource == stringerSource) { "JSON classes must use one selected platform JAR" }
        println("codec=$selection json_source=$jsonSource json_stringer_source=$stringerSource entries=$count encode_ns=$elapsed " +
            "thread_cpu_ns=${cpu ?: "unavailable"} thread_allocated_bytes=${allocated ?: "unavailable"} utf8_bytes=${bytes.size} " +
            "sha256=${sha256(bytes)} $highWater")
    }

    // Frozen pre-R75 object encoder; independent of the shared production field emitter.
    private fun legacyManifestJson(entries: Map<String, Entry>) = JSONObject().apply {
        validateManifest(entries)
        put("entries", JSONObject().apply {
            entries.forEach { (path, entry) ->
                validatePath(path)
                validateEntry(entry)
                put(path, JSONObject().apply {
                    put("content_hash", entry.hash)
                    put("size", entry.size)
                    put("modified_ms", entry.modifiedMs)
                    put("deleted", entry.deleted)
                    put("origin", entry.origin)
                    put("chunks", entry.chunks)
                    entry.objectKey?.let { put("object_key", it) }
                })
            }
        })
    }
}
