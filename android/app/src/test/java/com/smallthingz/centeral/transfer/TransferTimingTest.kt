package com.smallthingz.centeral.transfer

import java.util.Locale
import org.junit.Assert.*
import org.junit.Test

class TransferTimingTest {
    private val owner = TransferOwner("11".repeat(32), 7, "owned-provider")

    @Test fun oneStartAndValidatedFinalAcknowledgmentSeparatePayloadFromConfirmation() {
        val timing = OutgoingTransferTiming(owner, "session", 1_048_576)
        var clockCalls = 0
        timing.firstPayloadWrite(owner, "session", 0) { clockCalls++; 1_000_000_000 }
        timing.firstPayloadWrite(owner, "session", 65_536) { clockCalls++; error("Not sampled per chunk") }
        assertEquals(1, clockCalls)
        assertNull(timing.snapshot(owner, "session"))
        timing.finalDurableAcknowledgment(owner, "session", 1_048_576) { 3_000_000_000 }
        assertNull(timing.snapshot(owner, "session"))
        timing.complete(owner, "session") { 8_000_000_000 }
        assertEquals(TransferTimingSummary(1_048_576, 2_000_000_000, 5_000_000_000), timing.snapshot(owner, "session"))
    }

    @Test fun changedOwnerOrSessionAndInvalidatedAttemptCannotRecoverAValidSummary() {
        for ((changed, session) in listOf(
            owner.copy(accountId = "22".repeat(32)) to "session",
            owner.copy(accountGeneration = 8) to "session",
            owner.copy(providerGeneration = "replacement") to "session",
            owner to "replacement-session",
        )) {
            val timing = OutgoingTransferTiming(owner, "session", 10)
            timing.firstPayloadWrite(owner, "session", 0) { 1 }
            timing.finalDurableAcknowledgment(changed, session, 10) { 2 }
            timing.complete(owner, "session") { 3 }
            assertNull(timing.snapshot(owner, "session"))
        }
        val timing = OutgoingTransferTiming(owner, "session", 10)
        timing.firstPayloadWrite(owner, "session", 0) { 1 }
        timing.finalDurableAcknowledgment(owner, "session", 10) { 2 }
        timing.complete(owner, "session") { 3 }
        timing.invalidate()
        assertNull(timing.snapshot(owner, "session"))
    }

    @Test fun resumedEmptyIncompleteAndNonmonotonicSamplesExposeNoRate() {
        for ((size, offset, acknowledged, finishedAt) in listOf(
            listOf(10L, 5L, 10L, 3L),
            listOf(0L, 0L, 0L, 3L),
            listOf(10L, 0L, 5L, 3L),
            listOf(10L, 0L, 10L, 1L),
        )) {
            val timing = OutgoingTransferTiming(owner, "session", size)
            timing.firstPayloadWrite(owner, "session", offset) { 1 }
            timing.finalDurableAcknowledgment(owner, "session", acknowledged) { finishedAt }
            timing.complete(owner, "session") { 4 }
            assertNull(timing.snapshot(owner, "session"))
        }
        val premature = OutgoingTransferTiming(owner, "session", 10)
        premature.firstPayloadWrite(owner, "session", 0) { 1 }
        premature.complete(owner, "session") { 2 }
        assertNull(premature.snapshot(owner, "session"))
        assertThrows(IllegalArgumentException::class.java) { TransferTimingSummary(10, 0, 1) }
    }

    @Test fun receiptUsesBinaryUnitsLocaleAndNonzeroSubsecondPrecision() {
        val us = transferTimingPresentation(TransferTimingSummary(1_048_576, 250_000_000, 5_000_000_000), Locale.US)
        assertEquals("File data: 1,048,576 bytes in 0.250 s", us.payload)
        assertEquals("Average transfer rate: 4.00 MiB/s", us.rate)
        assertEquals("Confirmation wait: 5.000 s", us.confirmation)
        val german = transferTimingPresentation(TransferTimingSummary(1_048_576, 250_000_000, 0), Locale.GERMANY)
        assertTrue(german.payload.contains("0,250 s"))
        assertTrue(german.rate.contains("4,00 MiB/s"))
        val tiny = transferTimingPresentation(TransferTimingSummary(1, 1, 0), Locale.US)
        assertTrue(tiny.payload.contains("<0.000001 s"))
        assertFalse(tiny.rate.contains("Infinity"))
        assertFalse(tiny.rate.contains("NaN"))
    }
}
