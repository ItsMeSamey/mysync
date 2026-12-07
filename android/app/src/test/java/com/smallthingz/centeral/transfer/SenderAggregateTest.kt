package com.smallthingz.centeral.transfer

import org.junit.Assert.*
import org.junit.Test

class SenderAggregateTest {
    private val owner = TransferOwner("private-account", 7, "private-provider")

    @Test fun stageBoundariesIncludeInitialReadWithoutMovingPayloadClock() {
        var now = 10L
        val records = mutableListOf<String>()
        val aggregate = SenderAggregate(1, { now }, records::add)
        val timing = OutgoingTransferTiming(owner, "private-session", 7, aggregate)
        aggregate.measure(SenderStage.StagedRead) { now = 30 }
        timing.firstPayloadWrite(owner, "private-session", 0) { now }
        aggregate.measure(SenderStage.FrameEncode) { now = 35 }
        aggregate.measure(SenderStage.LocalWriteCall) { now = 75 }
        now = 100
        timing.finalDurableAcknowledgment(owner, "private-session", 7) { now }
        timing.complete(owner, "private-session") { 150 }
        timing.emitDiagnostic(owner, "private-session")
        assertTrue(records.isEmpty())
        timing.terminalValidated(owner, "private-session")
        timing.emitDiagnostic(owner, "private-session")
        timing.emitDiagnostic(owner, "private-session")
        val line = records.single()
        assertTrue(line.contains("payload_ns=70"))
        assertTrue(line.contains("staged_read_total_ns=20"))
        assertTrue(line.contains("frame_encode_total_ns=5"))
        assertTrue(line.contains("local_write_call_total_ns=40"))
        assertTrue(line.contains("staged_read_includes_first=true"))
        assertFalse(line.contains("private"))
        assertTrue(line.length <= 2048)
    }

    @Test fun preferredPolicyBoundaryCountsActualChunksInsteadOfProtocolMaximum() {
        for ((size, count) in listOf(PREFERRED_TRANSFER_CHUNK to 1, (PREFERRED_TRANSFER_CHUNK + 1) to 2)) {
            val records = mutableListOf<String>()
            val aggregate = SenderAggregate(1, { 1 }, records::add)
            repeat(count) { SenderStage.entries.forEach { aggregate.measure(it) { Unit } } }
            aggregate.emitCompleted(TransferTimingSummary(size.toLong(), 1, 0))
            SenderStage.entries.forEach { stage ->
                assertTrue(records.single().contains("${stage.field}_count=$count"))
            }
        }
        val invalidRecords = mutableListOf<String>()
        val incomplete = SenderAggregate(1, { 1 }, invalidRecords::add)
        SenderStage.entries.forEach { incomplete.measure(it) { Unit } }
        incomplete.emitCompleted(TransferTimingSummary(PREFERRED_TRANSFER_CHUNK.toLong() + 1, 1, 0))
        assertTrue("One chunk cannot cover the preferred-size tail", invalidRecords.isEmpty())
    }

    @Test fun bookkeepingFailureNeverReplacesOriginalActionOrItsException() {
        val original = IllegalStateException("original secret failure")
        for (badClock in listOf<() -> Long>({ error("clock") }, { -1 })) {
            val aggregate = SenderAggregate(1, badClock) { error("No record expected") }
            var calls = 0
            val actual = assertThrows(IllegalStateException::class.java) {
                aggregate.measure(SenderStage.StagedRead) { calls++; throw original }
            }
            assertSame(original, actual)
            assertEquals(1, calls)
            assertEquals(42, aggregate.measure(SenderStage.StagedRead) { 42 })
            aggregate.emitCompleted(TransferTimingSummary(7, 1, 0))
        }
        var clockCalls = 0
        var actions = 0
        val postFailure = SenderAggregate(1, { if (clockCalls++ == 0) 1 else error("post clock") }) {
            error("No record expected")
        }
        assertEquals(17, postFailure.measure(SenderStage.StagedRead) { actions++; 17 })
        assertEquals(1, actions)
        postFailure.emitCompleted(TransferTimingSummary(7, 1, 0))
    }

    @Test fun overflowAndIncompleteOrNonmonotonicSamplesNeverFabricateTotals() {
        for (times in listOf(listOf(0L, Long.MAX_VALUE, 0L, 1L), listOf(5L, 4L))) {
            val ticks = times.iterator()
            val records = mutableListOf<String>()
            val aggregate = SenderAggregate(1, { if (ticks.hasNext()) ticks.next() else 1 }, records::add)
            val chunks = times.size / 2
            repeat(chunks) { aggregate.measure(SenderStage.StagedRead) { Unit } }
            repeat(chunks) {
                aggregate.measure(SenderStage.FrameEncode) { Unit }
                aggregate.measure(SenderStage.LocalWriteCall) { Unit }
            }
            aggregate.emitCompleted(TransferTimingSummary(if (chunks == 2) PREFERRED_TRANSFER_CHUNK.toLong() + 1 else 7, 1, 0))
            assertTrue(records.isEmpty())
        }
        val records = mutableListOf<String>()
        val incomplete = SenderAggregate(1, { 1 }, records::add)
        incomplete.measure(SenderStage.StagedRead) { Unit }
        incomplete.emitCompleted(TransferTimingSummary(7, 1, 0))
        assertTrue(records.isEmpty())
    }

    @Test fun replacementResumeAndInvalidationSuppressOnlyDiagnosticsAndNeverLeakIdentity() {
        for (change in 0..2) {
            val records = mutableListOf<String>()
            val aggregate = SenderAggregate(1, { 1 }, records::add)
            val timing = OutgoingTransferTiming(owner, "private-session", 7, aggregate)
            SenderStage.entries.forEach { aggregate.measure(it) { Unit } }
            timing.firstPayloadWrite(owner, "private-session", if (change == 0) 1 else 0) { 1 }
            timing.finalDurableAcknowledgment(owner, "private-session", 7) { 2 }
            timing.complete(owner, "private-session") { 3 }
            timing.terminalValidated(owner, "private-session")
            if (change == 1) timing.invalidate()
            timing.emitDiagnostic(if (change == 2) owner.copy(accountGeneration = 8) else owner, "private-session")
            assertTrue(records.isEmpty())
        }
        val aggregate = SenderAggregate(1, { error("optional clock") }) { error("No record") }
        val timing = OutgoingTransferTiming(owner, "session", 7, aggregate)
        aggregate.measure(SenderStage.StagedRead) { Unit }
        timing.firstPayloadWrite(owner, "session", 0) { 1 }
        timing.finalDurableAcknowledgment(owner, "session", 7) { 2 }
        timing.complete(owner, "session") { 3 }
        assertEquals(TransferTimingSummary(7, 1, 1), timing.snapshot(owner, "session"))
    }

    @Test fun sinkFailureIsOneShotAndGateExcludesReleaseAndNonQa() {
        var calls = 0
        val aggregate = SenderAggregate(1, { 1 }) { calls++; error("sink unavailable") }
        SenderStage.entries.forEach { aggregate.measure(it) { Unit } }
        aggregate.emitCompleted(TransferTimingSummary(7, 1, 0))
        aggregate.emitCompleted(TransferTimingSummary(7, 1, 0))
        assertEquals(1, calls)
        assertTrue(SenderAggregate.enabled(true, "com.smallthingz.centeral.qa"))
        assertFalse(SenderAggregate.enabled(false, "com.smallthingz.centeral.qa"))
        assertFalse(SenderAggregate.enabled(true, "com.smallthingz.centeral"))
    }
}
