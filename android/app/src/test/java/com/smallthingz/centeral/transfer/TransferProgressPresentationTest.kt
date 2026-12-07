package com.smallthingz.centeral.transfer

import java.util.Locale
import org.junit.Assert.*
import org.junit.Test

class TransferProgressPresentationTest {
    @Test fun byteUnitsCoverZeroThresholdsAndLongMaximum() {
        assertEquals("Unknown size", formatTransferBytes(-1, Locale.US))
        assertEquals("0 B", formatTransferBytes(0, Locale.US))
        assertEquals("1023 B", formatTransferBytes(1023, Locale.US))
        assertEquals("1.0 KiB", formatTransferBytes(1024, Locale.US))
        assertEquals("2.0 MiB", formatTransferBytes(2_097_409, Locale.US))
        assertEquals("8.0 EiB", formatTransferBytes(Long.MAX_VALUE, Locale.US))
    }

    @Test fun observedCountsProduceBoundedNetworkProgress() {
        val incoming = progress(TransferPhase.Receiving, 196_608, 2_097_409)
        assertEquals("192.0 KiB / 2.0 MiB", incoming.byteLabel)
        assertEquals(9, incoming.percent)
        assertEquals(196_608.0 / 2_097_409, incoming.fraction!!.toDouble(), 0.000001)
        assertFalse(incoming.indeterminate)
        assertFalse(incoming.awaitingVerification)
        assertEquals(42, progress(TransferPhase.Sending, 900_544, 2_097_409).percent)
    }

    @Test fun nearMaximumDoesNotOverflowOrRoundToCompletion() {
        val almost = progress(TransferPhase.Sending, Long.MAX_VALUE - 1, Long.MAX_VALUE)
        assertEquals(99, almost.percent)
        val fraction = checkNotNull(almost.fraction)
        assertTrue(fraction < 1f)
        assertTrue(fraction > 0f)
        assertFalse(almost.awaitingVerification)
        val all = progress(TransferPhase.Sending, Long.MAX_VALUE, Long.MAX_VALUE)
        assertEquals(100, all.percent)
        assertEquals(1f, all.fraction!!, 0f)
        assertTrue(all.awaitingVerification)
    }

    @Test fun zeroUnknownAndInvalidCountsNeverInventPercentages() {
        for ((count, size) in listOf(0L to 0L, 12L to null, -1L to 12L, 13L to 12L, 0L to -1L)) {
            val view = progress(TransferPhase.Receiving, count, size)
            assertNull(view.percent)
            assertNull(view.fraction)
            assertTrue(view.indeterminate)
        }
        assertEquals("0 B / 0 B", progress(TransferPhase.Receiving, 0, 0).byteLabel)
        assertFalse(progress(TransferPhase.Receiving, 13, 12).awaitingVerification)
        assertFalse(progress(TransferPhase.Receiving, 12, null).awaitingVerification)
    }

    @Test fun savingNeverUsesNetworkCountAsSaveProgress() {
        val saving = progress(TransferPhase.SavingToProvider, 1024, 1024)
        assertNull(saving.percent)
        assertNull(saving.fraction)
        assertTrue(saving.indeterminate)
        assertFalse(saving.awaitingVerification)
        assertEquals("1.0 KiB / 1.0 KiB", saving.byteLabel)
        assertTrue(progress(TransferPhase.Receiving, 1024, 1024).awaitingVerification)
    }

    @Test fun inactiveAndCompletedStatesHaveCountsWithoutActiveIndicators() {
        for (phase in TransferPhase.entries.filterNot {
            it in setOf(TransferPhase.Sending, TransferPhase.Receiving, TransferPhase.SavingToProvider)
        }) {
            val view = progress(phase, 1024, 1024)
            assertEquals("1.0 KiB / 1.0 KiB", view.byteLabel)
            assertNull(view.percent)
            assertNull(view.fraction)
            assertFalse(view.indeterminate)
            assertFalse(view.awaitingVerification)
        }
    }

    private fun progress(phase: TransferPhase, count: Long, size: Long?) =
        transferProgressPresentation(phase, count, size, Locale.US)
}
