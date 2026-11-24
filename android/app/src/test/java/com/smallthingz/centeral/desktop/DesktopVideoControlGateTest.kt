package com.smallthingz.centeral.desktop

import org.junit.Assert.*
import org.junit.Test

class DesktopVideoControlGateTest {
    @Test
    fun submittedOutputOffersConfirmationButDoesNotAdmitInput() {
        val gate = DesktopVideoControlGate()
        val epoch = gate.snapshot().epoch
        var delivered = 0

        assertNull(gate.snapshot().manualConfirmationEpoch)
        assertNull(gate.withCurrentPicture { ++delivered })
        assertFalse(gate.confirmRendered(epoch))
        assertFalse(gate.confirmPicture(epoch))

        assertTrue(gate.noteOutput(epoch))
        val submitted = gate.snapshot()
        assertTrue(submitted.outputSubmitted)
        assertEquals(epoch, submitted.manualConfirmationEpoch)
        assertFalse(submitted.controlAllowed)
        assertEquals(DesktopPictureConfirmation.None, submitted.confirmation)
        assertNull(gate.withCurrentPicture { ++delivered })
        assertEquals(0, delivered)
    }

    @Test
    fun currentRenderedPictureAdmitsInputAndCannotBeDowngradedToManualProof() {
        val gate = DesktopVideoControlGate()
        val epoch = gate.invalidate()
        assertTrue(gate.noteOutput(epoch))
        assertTrue(gate.confirmRendered(epoch))

        assertTrue(gate.snapshot().controlAllowed)
        assertNull(gate.snapshot().manualConfirmationEpoch)
        assertEquals("delivered", gate.withCurrentPicture { "delivered" })

        assertTrue(gate.confirmPicture(epoch))
        assertEquals(DesktopPictureConfirmation.Rendered, gate.snapshot().confirmation)
    }

    @Test
    fun oldRenderCallbackCannotConfirmANewerRecoveryEpoch() {
        val gate = DesktopVideoControlGate()
        val oldEpoch = gate.invalidate()
        assertTrue(gate.noteOutput(oldEpoch))
        assertTrue(gate.confirmRendered(oldEpoch))
        val oldReadySnapshot = gate.snapshot()

        val currentEpoch = gate.invalidate()
        assertNotEquals(oldEpoch, currentEpoch)
        assertFalse(gate.noteOutput(oldEpoch))
        assertFalse(gate.confirmRendered(oldEpoch))
        assertFalse(gate.snapshot().outputSubmitted)
        assertFalse(gate.snapshot().controlAllowed)

        // Even after new output, an earlier callback cannot vouch for that picture.
        assertTrue(gate.noteOutput(currentEpoch))
        assertFalse(gate.confirmRendered(oldEpoch))
        assertFalse(gate.snapshot().controlAllowed)
        var delivered = 0
        assertTrue(oldReadySnapshot.controlAllowed)
        assertNull(gate.withCurrentPicture { ++delivered })
        assertEquals(0, delivered)

        assertTrue(gate.confirmRendered(currentEpoch))
        assertEquals(1, gate.withCurrentPicture { ++delivered })
    }

    @Test
    fun oldManualConfirmationCannotEnableFreshOutputUntilUserConfirmsItsEpoch() {
        val gate = DesktopVideoControlGate()
        val oldEpoch = gate.invalidate()
        assertTrue(gate.noteOutput(oldEpoch))
        val displayedButtonEpoch = requireNotNull(gate.snapshot().manualConfirmationEpoch)

        val currentEpoch = gate.invalidate()
        assertFalse(gate.confirmPicture(displayedButtonEpoch))
        assertFalse(gate.confirmPicture(currentEpoch))
        assertNull(gate.snapshot().manualConfirmationEpoch)
        assertTrue(gate.noteOutput(currentEpoch))
        assertFalse(gate.confirmPicture(displayedButtonEpoch))
        assertFalse(gate.snapshot().controlAllowed)

        assertEquals(currentEpoch, gate.snapshot().manualConfirmationEpoch)
        assertTrue(gate.confirmPicture(currentEpoch))
        assertEquals(DesktopPictureConfirmation.User, gate.snapshot().confirmation)
        assertTrue(gate.snapshot().controlAllowed)
        assertNull(gate.snapshot().manualConfirmationEpoch)

        var delivered = 0
        assertEquals(1, gate.withCurrentPicture { ++delivered })

        gate.invalidate()
        assertNull(gate.withCurrentPicture { ++delivered })
        assertEquals(1, delivered)
        assertFalse(gate.snapshot().controlAllowed)
    }
}
