package com.smallthingz.centeralsync

import java.io.File
import org.junit.Assert.*
import org.junit.Assume.assumeTrue
import org.junit.Test

class LocalReconciliationTest {
    companion object {
        @JvmStatic fun main(args: Array<String>) {
            require(args.isEmpty()) { "Configure the workload through R76_LOCAL_* environment variables" }
            require(System.getenv("R76_LOCAL_IMPL") != null) { "Select legacy or candidate" }
            LocalReconciliationTest().localReconciliationWorkload()
        }
    }

    @Test fun reconciliationPathsPreserveSortedUnionAndInputs() {
        val choices = listOf(
            emptySet(),
            linkedSetOf("a.txt", "c.txt"),
            linkedSetOf("d.txt", "b.txt"),
            linkedSetOf("c.txt", "a.txt"),
            linkedSetOf("資料.txt", "é.txt", "Z.txt", "😀.txt"),
            sortedSetOf(reverseOrder<String>(), "d.txt", "a.txt"),
        )
        for (base in choices) for (local in choices) for (remote in choices) for (observed in choices) {
            val inputs = listOf(base, local, remote, observed)
            val before = inputs.map { it.toList() }
            val actual = reconciliationPaths(base, local, remote, observed)
            assertEquals(legacyPaths(base, local, remote, observed).toList(), actual.toList())
            assertEquals(before, inputs.map { it.toList() })
        }
        // The production loop updates observations after capturing the path union.
        val observed = linkedSetOf("seen.txt")
        val captured = reconciliationPaths(emptySet(), emptySet(), emptySet(), observed)
        observed.clear()
        observed.add("later.txt")
        assertEquals(listOf("seen.txt"), captured.toList())
    }

    @Test fun newestPreservesAllSevenFieldsNullsAndLeftReferenceOnTies() {
        // Exercise the comparator's scalar domain directly, independently of metadata validation.
        val entries = mutableListOf<Entry?>(null)
        for (time in listOf(0L, Long.MAX_VALUE)) for (origin in listOf("a", "b"))
            for (hash in listOf("0".repeat(64), "f".repeat(64))) for (deleted in listOf(false, true))
                for (size in listOf(0L, Long.MAX_VALUE)) for (chunks in listOf(0, Int.MAX_VALUE))
                    for (key in listOf(null, "a", "b")) {
                        entries.add(Entry(hash, size, time, deleted, origin, chunks, key))
                    }
        for (left in entries) for (right in entries) {
            assertSame(legacyNewest(left, right), newest(left, right))
        }
        for (entry in entries.filterNotNull()) {
            val equalCopy = entry.copy()
            assertNotSame(entry, equalCopy)
            assertSame(entry, newest(entry, equalCopy))
            assertSame(equalCopy, newest(equalCopy, entry))
        }
    }

    @Test fun mergeEntryKeepsLegacyWinnerIdentityAndConflictFlag() {
        val hash = "a".repeat(64)
        val original = Entry(hash, 1, 10, false, "a", 1)
        val entries = listOf(null, original, original.copy(), original.copy(modifiedMs = 9),
            original.copy(modifiedMs = 11), original.copy(origin = "b"),
            original.copy(objectKey = "$hash-524288"), Entry("", 0, 12, true, "b", 0))
        for (base in entries) for (local in entries) for (remote in entries) {
            val expected = legacyMergeEntry(base, local, remote)
            val actual = mergeEntry(base, local, remote)
            assertSame(expected.first, actual.first)
            assertEquals(expected.second, actual.second)
        }
    }

    @Test fun localReconciliationWorkload() {
        val selection = System.getenv("R76_LOCAL_IMPL")
        assumeTrue("opt in with R76_LOCAL_IMPL=legacy|candidate", selection != null)
        require(selection == "legacy" || selection == "candidate")
        val scenario = System.getenv("R76_LOCAL_CASE") ?: "paths-overlap"
        val count = System.getenv("R76_LOCAL_ENTRIES")?.toInt() ?: 32_000
        require(count > 0)
        // Initialize the same production file for either selector, outside the measured operation.
        assertNull(newest(null, null))
        val run: () -> Any
        val verify: (Any) -> Unit
        when (scenario) {
            "paths-overlap", "paths-disjoint" -> {
                val inputs = List(4) { source ->
                    linkedSetOf<String>().apply {
                        for (index in count - 1 downTo 0) {
                            if (scenario == "paths-overlap" && source == 3 && index % 4 != 0) continue
                            val number = if (scenario == "paths-disjoint") index.toLong() * 4 + source else index.toLong()
                            add("documents/item-${number.toString().padStart(12, '0')}.txt")
                        }
                    }
                }
                val union = if (selection == "legacy") ::legacyPaths else ::reconciliationPaths
                run = { union(inputs[0], inputs[1], inputs[2], inputs[3]) }
                verify = { result ->
                    assertEquals(legacyPaths(inputs[0], inputs[1], inputs[2], inputs[3]).toList(),
                        (result as Set<*>).toList())
                }
            }
            "newest-early", "newest-late" -> {
                val left = arrayOfNulls<Entry>(count)
                val right = arrayOfNulls<Entry>(count)
                for (index in 0 until count) {
                    val hash = index.toString(16).padStart(64, '0')
                    val entry = Entry(hash, 1, index.toLong(), false, "a", 1, "$hash-524288")
                    if (scenario == "newest-early") {
                        val later = entry.copy(modifiedMs = entry.modifiedMs + 1)
                        left[index] = if (index % 2 == 0) entry else later
                        right[index] = if (index % 2 == 0) later else entry
                    } else {
                        left[index] = if (index % 4 == 0) entry.copy(objectKey = null) else entry
                        right[index] = when (index % 4) {
                            0 -> entry
                            1 -> entry.copy(objectKey = null)
                            2 -> entry.copy()
                            else -> entry
                        }
                    }
                }
                val choose = if (selection == "legacy") ::legacyNewest else ::newest
                run = { Array(count) { choose(left[it], right[it]) } }
                verify = { result ->
                    val winners = result as Array<*>
                    assertEquals(count, winners.size)
                    for (index in 0 until count) {
                        assertSame(legacyNewest(left[index], right[index]), winners[index])
                    }
                }
            }
            else -> error("Unknown R76_LOCAL_CASE: $scenario")
        }
        measure(selection!!, scenario, count, run, verify)
    }

    private fun measure(selection: String, scenario: String, count: Int, run: () -> Any, verify: (Any) -> Unit) {
        val warmups = System.getenv("R76_LOCAL_WARMUPS")?.toInt() ?: 0
        require(warmups >= 0)
        var warmupChecksum = 0
        repeat(warmups) { warmupChecksum = warmupChecksum xor System.identityHashCode(run()) }
        // Optional plain-JVM counters; no Android runtime, benchmark framework or allocation agent.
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
        allocation?.invoke(thread, threadId)
        cpuCounter?.invoke(thread)
        val allocatedBefore = (allocation?.invoke(thread, threadId) as? Long)?.takeIf { it >= 0 }
        val cpuBefore = (cpuCounter?.invoke(thread) as? Long)?.takeIf { it >= 0 }
        val started = System.nanoTime()
        val result = run()
        val elapsed = System.nanoTime() - started
        val cpuAfter = (cpuCounter?.invoke(thread) as? Long)?.takeIf { it >= 0 }
        val allocatedAfter = (allocation?.invoke(thread, threadId) as? Long)?.takeIf { it >= 0 }
        val cpu = if (cpuBefore != null && cpuAfter != null && cpuAfter >= cpuBefore) cpuAfter - cpuBefore else null
        val allocated = if (allocatedBefore != null && allocatedAfter != null && allocatedAfter >= allocatedBefore)
            allocatedAfter - allocatedBefore else null
        val highWater = File("/proc/self/status").takeIf { it.isFile }?.readLines()
            ?.firstOrNull { it.startsWith("VmHWM:") }
        // Capture counters and process HWM before running the legacy result oracle.
        verify(result)
        val productionSource = Class.forName("com.smallthingz.centeralsync.SyncRepositoryKt")
            .protectionDomain?.codeSource?.location
        check(productionSource != null) { "The workload must identify its selected production JAR" }
        println("implementation=$selection case=$scenario entries=$count warmups=$warmups warmup_checksum=$warmupChecksum " +
            "production_source=$productionSource elapsed_ns=$elapsed " +
            "thread_cpu_ns=${cpu ?: "unavailable"} thread_allocated_bytes=${allocated ?: "unavailable"} " +
            "${highWater ?: "VmHWM: unavailable"} verified=true")
    }

    // Frozen pre-R76 expressions; neither delegates to the new production helpers.
    private fun legacyPaths(base: Set<String>, local: Set<String>, remote: Set<String>, observed: Set<String>) =
        (base + local + remote + observed).toSortedSet()

    private fun legacyNewest(left: Entry?, right: Entry?): Entry? = when {
        left == null -> right
        right == null -> left
        compareValuesBy(left, right, Entry::modifiedMs, Entry::origin, Entry::hash,
            Entry::deleted, Entry::size, Entry::chunks, Entry::objectKey) >= 0 -> left
        else -> right
    }

    private fun legacyMergeEntry(baseline: Entry?, local: Entry?, remote: Entry?): Pair<Entry?, Boolean> {
        val localChanged = local != baseline
        val remoteChanged = remote != null && legacyNewest(remote, baseline) != baseline
        val conflict = localChanged && remoteChanged && local != remote
        val winner = when {
            localChanged && remoteChanged -> legacyNewest(local, remote)
            localChanged -> local
            remoteChanged -> remote
            else -> local ?: remote
        }
        return winner to conflict
    }
}
