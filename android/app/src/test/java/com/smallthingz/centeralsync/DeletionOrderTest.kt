package com.smallthingz.centeralsync

import android.app.Application
import kotlinx.coroutines.CancellationException
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [28, 35], application = Application::class, manifest = Config.NONE)
class DeletionOrderTest {
    @Test fun outgoingRecordsKeepStableExactBytesAndOwnTheirSnapshot() {
        // Valid metadata fixtures deliberately exercise every field and both keyed layouts.
        val first = Entry("a".repeat(64), 65_537, 101, false, "1".repeat(32), 3,
            "${"a".repeat(64)}-32768")
        val second = Entry("b".repeat(64), 524_289, 202, false, "2".repeat(32), 2,
            "${"b".repeat(64)}-524288")
        val legacy = Entry("c".repeat(64), 7, 303, false, "3".repeat(32), 1)
        val firstDeleted = Entry("", 0, 404, true, "4".repeat(32), 0)
        val secondDeleted = Entry("", 0, 505, true, "5".repeat(32), 0)
        val entries = linkedMapOf(
            "z-live.bin" to first,
            "m-deleted.txt" to firstDeleted,
            "unchanged-live.bin" to legacy,
            "a-live.bin" to second,
            "b-deleted.txt" to secondDeleted,
            "unchanged-deleted.txt" to firstDeleted,
            "caf\u00e9/legacy.bin" to legacy,
        )
        val remote = linkedMapOf(
            "unchanged-live.bin" to legacy.copy(),
            "unchanged-deleted.txt" to firstDeleted.copy(),
            // Equal content with a different revision must still be published.
            "a-live.bin" to second.copy(modifiedMs = 201),
        )
        val beforeEntries = entries.toMap()
        val beforeRemote = remote.toMap()
        val beforeOrder = entries.keys.toList()
        val lookups = mutableListOf<String>()
        val observedRemote = object : Map<String, Entry> by remote {
            override fun get(key: String): Entry? {
                lookups += key
                return remote[key]
            }
        }
        // Frozen pre-R142 construction: eager filter, stable Boolean sort, eager encoding.
        val frozen = entries.entries.filter { (path, entry) -> entry != remote[path] }
            .sortedBy { !it.value.deleted }
            .map { (path, entry) -> logRecord(path, entry) }
        val expected = listOf(
            "m-deleted.txt" to firstDeleted,
            "b-deleted.txt" to secondDeleted,
            "z-live.bin" to first,
            "a-live.bin" to second,
            "caf\u00e9/legacy.bin" to legacy,
        )

        val actual = outgoingLogRecords(entries, observedRemote)

        assertEquals(beforeOrder, lookups)
        assertEquals(expected, actual.map(::parseLogRecord))
        assertEquals(frozen.size, actual.size)
        frozen.indices.forEach { assertArrayEquals("record $it", frozen[it], actual[it]) }
        assertEquals(beforeEntries, entries)
        assertEquals(beforeRemote, remote)
        assertEquals(beforeOrder, entries.keys.toList())

        // Change values, membership and order after return; the old output must remain owned bytes.
        entries["m-deleted.txt"] = legacy
        entries.clear()
        entries["later.txt"] = secondDeleted
        remote.clear()
        remote["later.txt"] = first
        assertEquals(expected, actual.map(::parseLogRecord))
        frozen.indices.forEach { assertArrayEquals("retained record $it", frozen[it], actual[it]) }
    }

    @Test fun outgoingFilteringFinishesBeforeEncodingAndSkipsUnchangedInvalidEntries() {
        val invalid = Entry("", 1, 11, true, "1".repeat(32), 0)
        val valid = Entry("d".repeat(64), 1, 12, false, "2".repeat(32), 1)
        val entries = linkedMapOf("z-invalid.txt" to invalid, "a-later.txt" to valid)
        assertThrows(IllegalArgumentException::class.java) { logRecord("z-invalid.txt", invalid) }
        val denied = IllegalStateException("owned lookup failed after the invalid record")
        val lookups = mutableListOf<String>()
        val throwingRemote = object : Map<String, Entry> by emptyMap<String, Entry>() {
            override fun get(key: String): Entry? {
                lookups += key
                if (key == "a-later.txt") throw denied
                return null
            }
        }

        val frozenFailure = assertThrows(IllegalStateException::class.java) {
            entries.entries.filter { (path, entry) -> entry != throwingRemote[path] }
                .sortedBy { !it.value.deleted }
                .map { (path, entry) -> logRecord(path, entry) }
        }
        assertSame(denied, frozenFailure)
        assertEquals(entries.keys.toList(), lookups)
        lookups.clear()
        val actualFailure = assertThrows(IllegalStateException::class.java) {
            outgoingLogRecords(entries, throwingRemote)
        }
        assertSame(denied, actualFailure)
        assertEquals(entries.keys.toList(), lookups)

        // Filtering an equal invalid value must avoid its encoder entirely.
        val remote = mapOf("z-invalid.txt" to invalid.copy())
        val frozen = entries.entries.filter { (path, entry) -> entry != remote[path] }
            .sortedBy { !it.value.deleted }
            .map { (path, entry) -> logRecord(path, entry) }
        val actual = outgoingLogRecords(entries, remote)
        assertEquals(listOf("a-later.txt" to valid), actual.map(::parseLogRecord))
        assertEquals(frozen.size, actual.size)
        frozen.indices.forEach { assertArrayEquals(frozen[it], actual[it]) }
        assertTrue(outgoingLogRecords(entries, entries.toMap()).isEmpty())
    }

    @Test fun deletionFirstTraversalKeepsExactFailureAndCancellationPrefixes() {
        val live = Entry("e".repeat(64), 1, 21, false, "6".repeat(32), 1)
        val deleted = Entry("", 0, 22, true, "7".repeat(32), 0)
        val source = linkedMapOf(
            "q-live.txt" to live,
            "z-deleted.txt" to deleted,
            "a-live.txt" to live.copy(modifiedMs = 23),
            "b-deleted.txt" to deleted.copy(modifiedMs = 24),
            "m-live.txt" to live.copy(modifiedMs = 25),
        )
        val entries = source.entries.toList()
        val before = source.toList()
        val expected = listOf("z-deleted.txt", "b-deleted.txt", "q-live.txt", "a-live.txt", "m-live.txt")
        val frozen = entries.sortedBy { !it.value.deleted }
        assertEquals(expected, frozen.map { it.key })
        val controls = listOf(
            emptyList<Map.Entry<String, Entry>>(),
            entries.filter { it.value.deleted },
            entries.filter { !it.value.deleted },
            entries,
        )
        for (input in controls) {
            val visited = mutableListOf<Map.Entry<String, Entry>>()
            forEachDeletionFirst(input) { visited += it }
            val oracle = input.sortedBy { !it.value.deleted }
            assertEquals(oracle, visited)
            oracle.indices.forEach { assertSame(oracle[it], visited[it]) }
        }

        // Fail at both sides of the partition boundary, as well as the first/last action.
        for (stopIndex in listOf(0, 1, 2, 4)) {
            for (failure in listOf<RuntimeException>(
                IllegalStateException("owned application failure $stopIndex"),
                CancellationException("owned cancellation $stopIndex"),
            )) {
                val started = mutableListOf<String>()
                val completed = mutableListOf<String>()
                val thrown = assertThrows(RuntimeException::class.java) {
                    forEachDeletionFirst(entries) { item ->
                        assertSame(frozen[started.size], item)
                        started += item.key
                        if (item.key == expected[stopIndex]) throw failure
                        completed += item.key
                    }
                }
                assertSame(failure, thrown)
                assertEquals(expected.take(stopIndex + 1), started)
                assertEquals(expected.take(stopIndex), completed)
                assertEquals(before, source.toList())

                val retried = mutableListOf<String>()
                forEachDeletionFirst(entries) { retried += it.key }
                assertEquals(expected, retried)
            }
        }
    }
}
