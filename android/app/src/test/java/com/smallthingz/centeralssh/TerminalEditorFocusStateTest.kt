package com.smallthingz.centeralssh

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class TerminalEditorFocusStateTest {
    private class Fixture {
        val state = TerminalEditorFocusState()
        val oldHost = Any()
        val newHost = Any()
        val input = Any()

        init {
            state.attachHost(oldHost)
            state.resumeHost(oldHost)
            state.windowFocusChanged(oldHost, true)
        }

        fun rotate(focused: Boolean = true, imeVisible: Boolean = true, eligible: Boolean = true) {
            state.observe(oldHost, input, focused, imeVisible, eligible)
            state.pauseHost(oldHost, changingConfigurations = true)
            state.windowFocusChanged(oldHost, false)
            state.observe(oldHost, input, false, false, false)
            state.attachHost(newHost)
        }

        fun ready() {
            state.resumeHost(newHost)
            state.windowFocusChanged(newHost, true)
        }

        fun take(input: Any = this.input, eligible: Boolean = true, ready: Boolean = true) =
            state.takeRestoration(newHost, input, eligible, ready)
    }

    @Test fun coldEntryDoesNotRequestFocus() {
        val f = Fixture()
        assertFalse(f.state.takeRestoration(f.oldHost, f.input, true, true))
    }

    @Test fun activeEditingSurvivesRecreationAndIsClaimedOnlyOnce() {
        val f = Fixture()
        f.rotate()
        f.ready()
        // A newly attached field starts unfocused; this must not erase the inherited intent.
        f.state.observe(f.newHost, f.input, false, false, true)
        assertTrue(f.take())
        assertFalse(f.take())
    }

    @Test fun blurHiddenKeyboardAndUnavailableInputDoNotRestore() {
        for ((focused, ime, eligible) in listOf(
            Triple(false, true, true), Triple(true, false, true), Triple(true, true, false),
        )) {
            val f = Fixture()
            f.rotate(focused, ime, eligible)
            f.ready()
            assertFalse(f.take())
        }
    }

    @Test fun ordinaryBackgroundReturnDoesNotRestoreEvenAfterRecreation() {
        val f = Fixture()
        f.state.observe(f.oldHost, f.input, true, true, true)
        f.state.pauseHost(f.oldHost, changingConfigurations = false)
        f.state.attachHost(f.newHost)
        f.ready()
        assertFalse(f.take())
    }

    @Test fun replacementSessionRejectsAndConsumesOldIntent() {
        val f = Fixture()
        f.rotate()
        f.ready()
        assertFalse(f.take(input = Any()))
        assertFalse(f.take())
    }

    @Test fun blockedModalOrEndedInputCannotRestoreAfterItBecomesEligible() {
        val f = Fixture()
        f.rotate()
        assertFalse(f.take(eligible = false, ready = false))
        f.ready()
        assertFalse(f.take())
    }

    @Test fun staleOldHostCallbacksCannotEraseOrClaimNewHostIntent() {
        val f = Fixture()
        f.rotate()
        f.ready()
        f.state.observe(f.oldHost, f.input, false, false, false)
        f.state.pauseHost(f.oldHost, changingConfigurations = false)
        f.state.windowFocusChanged(f.oldHost, false)
        assertFalse(f.state.takeRestoration(f.oldHost, f.input, true, true))
        assertTrue(f.take())
    }

    @Test fun waitsForResumedFocusedReadyHostButNeverRetriesAfterWindowLoss() {
        val f = Fixture()
        f.rotate()
        assertFalse(f.take())
        f.state.resumeHost(f.newHost)
        assertFalse(f.take())
        f.ready()
        assertFalse(f.take(ready = false))
        f.state.windowFocusChanged(f.newHost, false)
        f.state.windowFocusChanged(f.newHost, true)
        assertFalse(f.take())
    }

    @Test fun temporaryReattachmentReadinessDoesNotLoseIntent() {
        val f = Fixture()
        f.rotate()
        f.ready()
        assertFalse(f.take(ready = false))
        assertTrue(f.take())
    }

    @Test fun manualEditingResumptionCancelsPendingAutomaticRestoration() {
        val f = Fixture()
        f.rotate()
        f.ready()
        f.state.observe(f.newHost, f.input, true, true, true)
        f.state.observe(f.newHost, f.input, true, false, true)
        assertFalse(f.take())
    }

    @Test fun validatedHandoffSurvivesTemporaryReadinessLossBeforeActualRequest() {
        val f = Fixture()
        f.rotate()
        f.ready()
        assertTrue(f.state.validateRestoration(f.newHost, f.input, true))
        // A frame-waiting effect may be canceled here; it has not claimed the handoff yet.
        assertFalse(f.take(ready = false))
        assertTrue(f.state.validateRestoration(f.newHost, f.input, true))
        assertTrue(f.take())
        assertFalse(f.take())
    }

    @Test fun interruptionAfterValidationCannotRestoreEvenIfCurrentFlagsRecover() {
        for (interrupt in listOf<(Fixture) -> Unit>(
            { f ->
                f.state.windowFocusChanged(f.newHost, false)
                f.state.windowFocusChanged(f.newHost, true)
            },
            { f ->
                f.state.pauseHost(f.newHost, changingConfigurations = false)
                f.state.resumeHost(f.newHost)
            },
            { f -> f.state.validateRestoration(f.newHost, f.input, false) },
        )) {
            val f = Fixture()
            f.rotate()
            f.ready()
            assertTrue(f.state.validateRestoration(f.newHost, f.input, true))
            interrupt(f)
            assertFalse(f.take())
        }
    }

    @Test fun lostWindowOwnershipBeforeConfigurationPauseCannotArmRestoration() {
        val f = Fixture()
        f.state.observe(f.oldHost, f.input, true, true, true)
        // Window ownership is known lost even if the Compose blur/IME update has not arrived.
        f.state.windowFocusChanged(f.oldHost, false)
        f.state.pauseHost(f.oldHost, changingConfigurations = true)
        f.state.attachHost(f.newHost)
        f.ready()
        assertFalse(f.take())
    }
}
