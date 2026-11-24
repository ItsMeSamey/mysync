package com.smallthingz.centeral.desktop

import org.junit.Assert.*
import org.junit.Test

class DesktopControlFeedbackTest {
    @Test fun videoRecoveryAndReadinessAreNotReportedAsRevokedPermission() {
        val recovery = "Control paused while the desktop video recovers"
        assertEquals(recovery, desktopControlUnavailableReason(true, true, true, false, recovery))
        assertEquals("Waiting for the control connection",
            desktopControlUnavailableReason(false, true, false, true, recovery))
        assertEquals("Waiting for control availability",
            desktopControlUnavailableReason(false, true, true, true, recovery))
        assertEquals("Control permission unavailable",
            desktopControlUnavailableReason(false, false, true, true, recovery))
        assertEquals("Control permission unavailable",
            desktopControlUnavailableReason(false, false, false, true, recovery))
    }

    @Test fun qaDiagnosticsAreBoundedAndDisabledOutsideQa() {
        val codes = mutableListOf<DesktopPauseCause>()
        val disabled = DesktopPauseDiagnostics(false) { codes.add(it) }
        repeat(40) { disabled.note(DesktopPauseCause.NATIVE_QUEUE_STALE) }
        assertTrue(codes.isEmpty())
        val enabled = DesktopPauseDiagnostics(true) { codes.add(it) }
        repeat(100) { enabled.note(DesktopPauseCause.NATIVE_QUEUE_STALE) }
        assertEquals(32, codes.size)
        assertTrue(codes.all { it == DesktopPauseCause.NATIVE_QUEUE_STALE })
    }

    @Test fun failedDiagnosticSinkCannotInterruptPauseOrRetryWithoutBound() {
        var calls = 0
        val diagnostic = DesktopPauseDiagnostics(true) { calls++; error("owned diagnostic fixture") }
        repeat(100) { diagnostic.note(DesktopPauseCause.REMOTE_PAUSE) }
        assertEquals(32, calls)
    }
}
