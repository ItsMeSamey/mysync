package com.smallthingz.centeralsync

import org.junit.Assert.*
import org.junit.Assume.assumeTrue
import org.junit.Test

class EntryValidationTest {
    companion object {
        @JvmStatic fun main(args: Array<String>) {
            require(args.isEmpty()) { "Configure the workload through R95_* environment variables" }
            require(System.getenv("R95_IMPL") != null) { "Select R95_IMPL=legacy|candidate" }
            EntryValidationTest().entryValidationWorkload()
        }
    }

    private val hash = "0123456789abcdef".repeat(4)
    private val manifestOriginPattern = Regex("[0-9a-fA-F-]{1,128}")
    private val manifestHashPattern = Regex("[0-9a-f]{64}")

    private fun live(size: Long = 32_769, chunkSize: Int? = 32768) =
        Entry(hash, size, 123, false, "aB-09F", chunkCount(size, chunkSize ?: 524288),
            chunkSize?.let { "$hash-$it" })

    private fun tombstone() = Entry("", 0, Long.MAX_VALUE, true, "-", 0)

    private fun outcome(entry: Entry, legacy: Boolean): Pair<Class<out Exception>, String?>? =
        try {
            if (legacy) frozenValidateEntry(entry) else validateEntry(entry)
            null
        } catch (failure: Exception) {
            failure.javaClass to failure.message
        }

    private fun assertOutcome(entry: Entry, message: String? = null) {
        val expected = message?.let { IllegalArgumentException::class.java to it }
        assertEquals("Published validator for $entry", expected, outcome(entry, true))
        assertEquals("Production validator for $entry", expected, outcome(entry, false))
    }

    @Test fun validLayoutsAndTombstonesMatchPublishedValidator() {
        for (layout in listOf(null, 32768, 524288)) {
            val size = (layout ?: 524288).toLong()
            for (bytes in listOf(0L, 1L, size, size + 1, size * Int.MAX_VALUE)) {
                for (timestamp in listOf(0L, Long.MAX_VALUE)) {
                    assertOutcome(live(bytes, layout).copy(modifiedMs = timestamp))
                }
            }
        }
        assertOutcome(tombstone())
        assertOutcome(tombstone().copy(modifiedMs = 0, origin = "F".repeat(128)))
        for (entry in listOf(
            tombstone().copy(hash = "a"), tombstone().copy(size = 1),
            tombstone().copy(chunks = 1), tombstone().copy(chunks = -1),
            tombstone().copy(objectKey = ""), tombstone().copy(objectKey = "$hash-32768"),
        )) assertOutcome(entry, "Invalid deleted manifest entry")
    }

    @Test fun originAndHashMatchPublishedAsciiCaseAndLengthRules() {
        val entry = live(chunkSize = null)
        for (length in listOf(0, 1, 127, 128, 129)) {
            val origin = "-".repeat(length)
            val error = if (length in 1..128) null else "Invalid manifest origin"
            assertOutcome(entry.copy(origin = origin), error)
            assertOutcome(tombstone().copy(origin = origin), error)
        }
        for (length in listOf(0, 1, 63, 64, 65, 128)) {
            assertOutcome(entry.copy(hash = "a".repeat(length)),
                if (length == 64) null else "Invalid manifest content hash")
        }
        for (code in 0..127) {
            val char = code.toChar()
            val originError = if (char in "0123456789abcdefABCDEF-") null else "Invalid manifest origin"
            val hashError = if (char in "0123456789abcdef") null else "Invalid manifest content hash"
            for (origin in listOf("${char}aB-", "aB-$char")) {
                assertOutcome(entry.copy(origin = origin), originError)
                assertOutcome(tombstone().copy(origin = origin), originError)
            }
            for (value in listOf(char + hash.drop(1), hash.dropLast(1) + char)) {
                assertOutcome(entry.copy(hash = value), hashError)
            }
        }
    }

    @Test fun unicodeAndSurrogatesMatchPublishedMetadataRejection() {
        val entry = live(chunkSize = null)
        for (value in listOf("é", "Ａ", "ａ", "١", "０", "\u0085", "\u200d",
            "\uD800", "\uDC00", "\uD83D\uDE00")) {
            assertOutcome(entry.copy(origin = "a${value}F"), "Invalid manifest origin")
            assertOutcome(tombstone().copy(origin = value), "Invalid manifest origin")
            assertOutcome(entry.copy(hash = "a".repeat(64 - value.length) + value),
                "Invalid manifest content hash")
        }
    }

    @Test fun objectKeysMatchPublishedExactIdentityAndSuffixRules() {
        val entry = live()
        val keys = listOf(
            "", hash, "$hash-", "${"b".repeat(64)}-32768", "${hash.uppercase()}-32768",
            "${hash.dropLast(1)}-32768", "0$hash-32768", "${hash}x32768", "$hash/32768",
            "$hash--32768", "$hash-032768", "$hash-+32768", "$hash-32768 ",
            "$hash-32768\n", "$hash-32768\u0000", "$hash-32768x", "$hash-32768-32768",
            "$hash-524288x", "$hash-0524288", "$hash-5242880", "$hash-2147483648",
            "$hash-0", "$hash-16384", "$hash-٣٢٧٦٨", "$hash-\uD800",
        )
        for (key in keys) assertOutcome(entry.copy(objectKey = key), "Invalid immutable object identity")
    }

    @Test fun chunkCountsAndCombinedErrorsKeepPublishedPrecedence() {
        for (layout in listOf(null, 32768, 524288)) {
            val entry = live(0, layout)
            for (chunks in listOf(Int.MIN_VALUE, -1, 0, 2, Int.MAX_VALUE)) {
                assertOutcome(entry.copy(chunks = chunks), "Manifest chunk count does not match size")
            }
            val limit = (layout ?: 524288).toLong() * Int.MAX_VALUE
            assertOutcome(entry.copy(size = limit, chunks = Int.MAX_VALUE))
            for (size in listOf(limit + 1, Long.MAX_VALUE)) {
                assertOutcome(entry.copy(size = size, chunks = -1), "File requires too many chunks")
            }
        }
        val entry = live()
        val invalid = listOf(
            entry.copy(size = -1, origin = "", hash = "", objectKey = "", chunks = -1) to
                "Invalid manifest entry size or timestamp",
            entry.copy(modifiedMs = -1, origin = "", hash = "") to
                "Invalid manifest entry size or timestamp",
            tombstone().copy(size = -1, origin = "", hash = "a") to
                "Invalid manifest entry size or timestamp",
            entry.copy(origin = "", hash = "", objectKey = "", chunks = -1) to
                "Invalid manifest origin",
            tombstone().copy(origin = "g", hash = "a", size = 1, chunks = -1, objectKey = "") to
                "Invalid manifest origin",
            tombstone().copy(hash = "a", size = 1, chunks = -1, objectKey = "") to
                "Invalid deleted manifest entry",
            entry.copy(hash = "A".repeat(64), size = Long.MAX_VALUE, objectKey = "", chunks = -1) to
                "Invalid manifest content hash",
            entry.copy(size = Long.MAX_VALUE, objectKey = "", chunks = -1) to
                "Invalid immutable object identity",
            entry.copy(size = Long.MAX_VALUE, chunks = -1) to "File requires too many chunks",
            entry.copy(chunks = -1) to "Manifest chunk count does not match size",
        )
        for ((value, message) in invalid) assertOutcome(value, message)
    }

    @Test fun entryValidationWorkload() {
        val selection = System.getenv("R95_IMPL")
        assumeTrue("opt in with R95_IMPL=legacy|candidate", selection != null)
        require(selection == "legacy" || selection == "candidate")
        val count = requireNotNull(System.getenv("R95_ENTRIES")).toInt()
        val warmups = requireNotNull(System.getenv("R95_WARMUPS")).toInt()
        val repeats = requireNotNull(System.getenv("R95_REPEATS")).toInt()
        require(count > 0 && warmups > 0 && repeats > 0)
        val entries = Array(count, ::workloadEntry)
        // Both artifacts run this driver against their own production implementation.
        assertEquals(count.toLong() * warmups, validateBatch(entries, warmups))

        // Match existing JVM counter access through reflection for Android's classpath.
        val art = System.getProperty("java.vm.name") == "Dalvik"
        val thread = if (art) null else runCatching {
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
        fun allocatedBytes(): Long? = if (art) {
            android.os.Debug.getRuntimeStat("art.gc.bytes-allocated")?.toLongOrNull()
        } else {
            (allocation?.invoke(thread, threadId) as? Long)?.takeIf { it >= 0 }
        }
        fun cpuNanos(): Long? = if (art) android.os.Debug.threadCpuTimeNanos().takeIf { it >= 0 } else {
            (cpuCounter?.invoke(thread) as? Long)?.takeIf { it >= 0 }
        }
        allocatedBytes()
        cpuNanos()
        val allocatedBefore = allocatedBytes()
        val cpuBefore = cpuNanos()
        val start = System.nanoTime()
        val calls = validateBatch(entries, repeats)
        val elapsed = System.nanoTime() - start
        val cpuAfter = cpuNanos()
        val allocatedAfter = allocatedBytes()
        val cpu = if (cpuBefore != null && cpuAfter != null && cpuAfter > cpuBefore)
            cpuAfter - cpuBefore else null
        val allocated = if (allocatedBefore != null && allocatedAfter != null && allocatedAfter >= allocatedBefore)
            allocatedAfter - allocatedBefore else null

        // Counters include boundary sampling overhead. All oracles run after sampling.
        assertEquals(count.toLong() * repeats, calls)
        for (index in entries.indices) {
            assertEquals(workloadEntry(index), entries[index])
            assertOutcome(entries[index])
        }
        println("impl=$selection entries=$count warmups=$warmups repeats=$repeats calls=$calls " +
            "elapsed_ns=$elapsed thread_cpu_ns=${cpu ?: "unavailable"} " +
            "allocated_bytes=${allocated ?: "unavailable"} allocation_scope=${if (art) "art-process" else "jvm-thread"} " +
            "verified=true")
    }

    private fun workloadEntry(index: Int): Entry {
        val hex = "0123456789abcdef"
        val contentHash = buildString(64) {
            for (position in 0 until 64) append(hex[(index + position * 7) and 15])
        }
        val origin = if ((index / 4) % 16 == 0) "aB-0".repeat(32) else "aB-0123456789"
        val layout = index % 4
        if (layout == 3) return Entry("", 0, index.toLong(), true, origin, 0)
        val chunkSize = if (layout == 1) 32768 else 524288
        val size = if (index % 16 < 3) 0L else chunkSize + (index % 4096).toLong()
        return Entry(contentHash, size, index.toLong(), false, origin, chunkCount(size, chunkSize),
            if (layout == 0) null else "$contentHash-$chunkSize")
    }

    private fun validateBatch(entries: Array<Entry>, repeats: Int): Long {
        var calls = 0L
        repeat(repeats) {
            for (entry in entries) {
                validateEntry(entry)
                calls++
            }
        }
        return calls
    }

    // Published 623abe6c logic with cached instance patterns, used only as a correctness oracle.
    private fun frozenValidateEntry(entry: Entry) {
        require(entry.size >= 0 && entry.modifiedMs >= 0) { "Invalid manifest entry size or timestamp" }
        require(manifestOriginPattern.matches(entry.origin)) { "Invalid manifest origin" }
        if (entry.deleted) {
            require(entry.hash.isEmpty() && entry.size == 0L && entry.chunks == 0 && entry.objectKey == null) {
                "Invalid deleted manifest entry"
            }
        } else {
            require(manifestHashPattern.matches(entry.hash)) { "Invalid manifest content hash" }
            val size = if (entry.objectKey == null) 512 * 1024 else {
                require(entry.objectKey == "${entry.hash}-32768" || entry.objectKey == "${entry.hash}-524288") {
                    "Invalid immutable object identity"
                }
                objectChunkSize(entry.objectKey)!!
            }
            require(entry.chunks == chunkCount(entry.size, size)) { "Manifest chunk count does not match size" }
        }
    }
}
