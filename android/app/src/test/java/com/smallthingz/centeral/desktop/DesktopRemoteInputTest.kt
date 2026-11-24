package com.smallthingz.centeral.desktop

import android.view.KeyEvent
import org.junit.Assert.*
import org.junit.Test

class DesktopRemoteInputTest {
    private val owner = DesktopStreamOwner("account", 4, "desktop", 9)

    private class Fixture(
        owner: DesktopStreamOwner,
        requireRemoteAcknowledgement: Boolean = false,
        enableRepeat: Boolean = false,
    ) {
        val attempts = mutableListOf<DesktopInputEvent>()
        val statuses = mutableListOf<DesktopControlStatus>()
        var accept: (DesktopInputEvent) -> Boolean = { true }
        var failures = 0
        val input = DesktopRemoteInput(
            owner,
            DesktopInputSink { _, event -> attempts.add(event); accept(event) },
            { statuses.add(it) },
            { failures++ },
            requireRemoteAcknowledgement = requireRemoteAcknowledgement,
        )
        init {
            if (enableRepeat) input.updateCapabilities(committedText = true, keyRepeat = true)
            input.updateContext(owner, visible = true, permissionGranted = true)
            input.setFocused(true)
            check(input.resume(owner))
        }
    }

    @Test fun videoPauseReasonSurvivesRefreshAndKeepsHeldInputReleased() {
        val f = Fixture(owner)
        assertTrue(f.input.key(KeyEvent.KEYCODE_A, true))
        assertTrue(f.input.button(DesktopPointerButton.Right, true))
        val video = "Control paused while the desktop video recovers"
        f.input.updateContext(owner, true, false, unavailableReason = video)
        assertEquals(video, f.statuses.last().reason)
        assertFalse(f.input.isActive())
        assertFalse(f.input.key(KeyEvent.KEYCODE_B, true))
        assertEquals(1, f.attempts.count { it == DesktopInputEvent.ReleaseAll })
        f.input.setFocused(false)
        assertEquals("Control paused when focus moved", f.statuses.last().reason)
        val statusCount = f.statuses.size
        repeat(3) { f.input.updateContext(owner, true, false, unavailableReason = video) }
        assertEquals(statusCount, f.statuses.size)
        assertEquals("Control paused when focus moved", f.statuses.last().reason)
        assertEquals(1, f.attempts.count { it == DesktopInputEvent.ReleaseAll })
        f.input.updateContext(owner, true, true)
        f.input.setFocused(true)
        assertFalse(f.input.isActive())
        assertTrue(f.input.resume(owner))
        assertEquals(2, f.attempts.count { it == DesktopInputEvent.Resume })
    }

    @Test fun pendingConnectionAndActualPermissionLossRemainDistinctWithoutImplicitResume() {
        val f = Fixture(owner, requireRemoteAcknowledgement = true)
        assertTrue(f.statuses.last().requested)
        val waiting = "Waiting for the control connection"
        f.input.updateContext(owner, true, false, unavailableReason = waiting)
        assertEquals(waiting, f.statuses.last().reason)
        assertFalse(f.statuses.last().requested)
        assertEquals(1, f.attempts.count { it == DesktopInputEvent.ReleaseAll })
        f.input.updateContext(owner, true, false)
        assertEquals("Control permission unavailable", f.statuses.last().reason)
        f.input.updateContext(owner, true, true)
        assertFalse(f.input.isActive())
        assertFalse(f.input.acknowledgeResume(owner))
        assertTrue(f.input.resume(owner))
        assertTrue(f.statuses.last().requested)
        assertEquals(1, f.attempts.count { it == DesktopInputEvent.ReleaseAll })
    }

    @Test fun fittedImageRejectsLetterboxAndMapsBothEdges() {
        val rect = DesktopContentRect.fit(1080, 1920, 1920, 1080)!!
        assertNull(rect.normalize(0f, 0f))
        assertEquals(DesktopInputEvent.PointerMove(0, 0), rect.normalize(rect.left, rect.top))
        assertEquals(
            DesktopInputEvent.PointerMove(65535, 65535),
            rect.normalize(rect.left + rect.width - 1, rect.top + rect.height - 1),
        )
        assertNull(rect.normalize(rect.left + rect.width, rect.top))
        assertNull(DesktopContentRect(Float.NaN, 0f, 20f, 20f).normalize(1f, 1f))
        assertNull(DesktopContentRect.fit(0, 100, 1920, 1080))
    }

    @Test fun distinguishesPhysicalNavigationFromAndroidSystemKeys() {
        assertEquals(14, androidKeyToEvdev(KeyEvent.KEYCODE_DEL))
        assertEquals(111, androidKeyToEvdev(KeyEvent.KEYCODE_FORWARD_DEL))
        assertEquals(102, androidKeyToEvdev(KeyEvent.KEYCODE_MOVE_HOME))
        assertEquals(28, androidKeyToEvdev(KeyEvent.KEYCODE_ENTER))
        assertEquals(96, androidKeyToEvdev(KeyEvent.KEYCODE_NUMPAD_ENTER))
        assertEquals(87, androidKeyToEvdev(KeyEvent.KEYCODE_F11))
        assertEquals(88, androidKeyToEvdev(KeyEvent.KEYCODE_F12))
        assertNull(androidKeyToEvdev(KeyEvent.KEYCODE_HOME))
        assertNull(androidKeyToEvdev(KeyEvent.KEYCODE_BACK))
        assertNull(androidKeyToEvdev(KeyEvent.KEYCODE_POWER))
        assertNull(androidKeyToEvdev(KeyEvent.KEYCODE_VOLUME_UP))
        assertNull(androidKeyToEvdev(KeyEvent.KEYCODE_UNKNOWN))
    }

    @Test fun focusLossReleasesOnceAndFocusReturnDoesNotResume() {
        val f = Fixture(owner)
        assertTrue(f.input.key(KeyEvent.KEYCODE_CTRL_LEFT, true))
        assertTrue(f.input.button(DesktopPointerButton.Left, true))
        f.input.setFocused(false)
        f.input.setFocused(false)
        f.input.setFocused(true)
        assertFalse(f.input.isActive())
        assertFalse(f.input.key(KeyEvent.KEYCODE_A, true))
        assertEquals(1, f.attempts.count { it == DesktopInputEvent.ReleaseAll })
        assertTrue(f.input.resume(owner))
        assertEquals(2, f.attempts.count { it == DesktopInputEvent.Resume })
    }

    @Test fun oldOwnerCannotResumeAfterAccountChange() {
        val f = Fixture(owner)
        f.input.updateContext(owner.copy(accountGeneration = 5), true, true)
        assertFalse(f.input.resume(owner))
        assertFalse(f.input.resume(owner.copy(accountGeneration = 5)))
        assertEquals(1, f.attempts.count { it == DesktopInputEvent.ReleaseAll })
        assertFalse(f.input.isActive())
    }

    @Test fun backgroundAndPermissionLossRequireExplicitResume() {
        val f = Fixture(owner)
        f.input.updateContext(owner, false, true)
        assertFalse(f.input.resume(owner))
        f.input.updateContext(owner, true, false)
        assertFalse(f.input.resume(owner))
        f.input.updateContext(owner, true, true)
        assertFalse(f.input.isActive())
        assertTrue(f.input.resume(owner))
    }

    @Test fun repeatedDownsDoNotCreateStuckOrDuplicateKeys() {
        val f = Fixture(owner)
        assertTrue(f.input.key(KeyEvent.KEYCODE_A, true))
        assertTrue(f.input.key(KeyEvent.KEYCODE_A, true, repeatCount = 1))
        assertTrue(f.input.key(KeyEvent.KEYCODE_A, true))
        assertTrue(f.input.key(KeyEvent.KEYCODE_A, false))
        assertTrue(f.input.key(KeyEvent.KEYCODE_A, false))
        assertEquals(
            listOf(
                DesktopInputEvent.Key(30, DesktopInputEdge.Pressed),
                DesktopInputEvent.Key(30, DesktopInputEdge.Released),
            ),
            f.attempts.filterIsInstance<DesktopInputEvent.Key>(),
        )
    }

    @Test fun unacknowledgedPressCannotBecomeARepeatOrReleaseAfterAcknowledgement() {
        val f = Fixture(owner, requireRemoteAcknowledgement = true, enableRepeat = true)
        assertFalse(f.input.isActive())
        assertFalse(f.statuses.last().active)
        assertTrue(f.statuses.last().requested)
        assertTrue(f.input.resume(owner))
        assertFalse(f.input.key(KeyEvent.KEYCODE_A, true))
        assertFalse(f.input.pointer(DesktopInputEvent.PointerMove(100, 200)))
        assertFalse(f.input.button(DesktopPointerButton.Left, true))
        assertFalse(f.input.commitText("not sent"))
        assertFalse(f.input.scroll(0.0, 1.0))
        assertEquals(listOf(DesktopInputEvent.Resume), f.attempts)
        assertTrue(f.input.acknowledgeResume(owner))
        assertFalse(f.input.acknowledgeResume(owner))
        assertTrue(f.input.isActive())
        assertTrue(f.input.key(KeyEvent.KEYCODE_A, true, repeatCount = 1))
        assertTrue(f.input.key(KeyEvent.KEYCODE_A, false))
        assertTrue(f.input.button(DesktopPointerButton.Left, false))
        assertEquals(listOf(DesktopInputEvent.Resume), f.attempts)
        assertTrue(f.input.key(KeyEvent.KEYCODE_A, true))
        assertTrue(f.input.key(KeyEvent.KEYCODE_A, true, repeatCount = 1))
        assertTrue(f.input.key(KeyEvent.KEYCODE_A, false))
        assertEquals(listOf(
            DesktopInputEvent.Resume,
            DesktopInputEvent.Key(30, DesktopInputEdge.Pressed),
            DesktopInputEvent.KeyRepeat(30),
            DesktopInputEvent.Key(30, DesktopInputEdge.Released),
        ), f.attempts)
        f.input.close()
    }

    @Test fun pendingRequestIsReleasedOnceOnFocusLossAndOldAcknowledgementCannotResumeIt() {
        val f = Fixture(owner, requireRemoteAcknowledgement = true)
        f.input.setFocused(false)
        f.input.setFocused(false)
        f.input.setFocused(true)
        assertFalse(f.input.acknowledgeResume(owner))
        assertFalse(f.input.isActive())
        assertFalse(f.statuses.last().requested)
        assertEquals(listOf(DesktopInputEvent.Resume, DesktopInputEvent.ReleaseAll), f.attempts)
        assertTrue(f.input.resume(owner))
        assertFalse(f.input.acknowledgeResume(owner.copy(accountGeneration = 5)))
        assertTrue(f.input.acknowledgeResume(owner))
        assertEquals(2, f.attempts.count { it == DesktopInputEvent.Resume })
        f.input.close()
    }

    @Test fun capabilityChangeAndTransportRetirementCancelPendingControl() {
        val f = Fixture(owner, requireRemoteAcknowledgement = true)
        f.input.updateCapabilities(committedText = true, keyRepeat = true)
        assertFalse(f.input.acknowledgeResume(owner))
        assertEquals(DesktopInputEvent.ReleaseAll, f.attempts.last())
        assertTrue(f.input.resume(owner))
        val beforeRetire = f.attempts.size
        f.input.retireAfterTransportStop("Native transport closed")
        assertFalse(f.input.acknowledgeResume(owner))
        assertFalse(f.input.resume(owner))
        assertFalse(f.statuses.last().requested)
        assertEquals(beforeRetire, f.attempts.size)
    }

    @Test fun duplicateMousePathsProduceOnePressAndOneRelease() {
        val f = Fixture(owner)
        f.input.button(DesktopPointerButton.Right, true)
        f.input.button(DesktopPointerButton.Right, true)
        f.input.button(DesktopPointerButton.Right, false)
        f.input.button(DesktopPointerButton.Right, false)
        assertEquals(2, f.attempts.filterIsInstance<DesktopInputEvent.PointerButton>().size)
    }

    @Test fun cancelledKeyReleasesEverythingAndPauses() {
        val f = Fixture(owner)
        f.input.key(KeyEvent.KEYCODE_SHIFT_LEFT, true)
        f.input.key(KeyEvent.KEYCODE_A, true)
        assertTrue(f.input.key(KeyEvent.KEYCODE_A, false, cancelled = true))
        assertFalse(f.input.isActive())
        assertEquals(DesktopInputEvent.ReleaseAll, f.attempts.last())
    }

    @Test fun fractionalScrollAccumulatesAndLargeDeltasStayBounded() {
        val f = Fixture(owner)
        repeat(3) { assertTrue(f.input.scroll(0.0, 0.25)) }
        assertTrue(f.attempts.none { it is DesktopInputEvent.Scroll })
        assertTrue(f.input.scroll(0.0, 0.25))
        assertEquals(DesktopInputEvent.Scroll(DesktopScrollAxis.Vertical, 1), f.attempts.last())
        assertTrue(f.input.scroll(10000.0, -10000.0))
        assertEquals(
            listOf(
                DesktopInputEvent.Scroll(DesktopScrollAxis.Horizontal, 8),
                DesktopInputEvent.Scroll(DesktopScrollAxis.Vertical, -8),
            ),
            f.attempts.takeLast(2),
        )
        assertFalse(f.input.scroll(Double.NaN, 0.0))
    }

    @Test fun rejectedReleaseAttemptsReleaseAllAndPermanentlyRetiresTransport() {
        val f = Fixture(owner)
        f.input.key(KeyEvent.KEYCODE_CTRL_LEFT, true)
        f.accept = { it !is DesktopInputEvent.Key || it.state != DesktopInputEdge.Released }
        assertFalse(f.input.key(KeyEvent.KEYCODE_CTRL_LEFT, false))
        assertEquals(DesktopInputEvent.ReleaseAll, f.attempts.last())
        assertEquals(1, f.failures)
        assertFalse(f.input.isActive())
        assertFalse(f.input.resume(owner))
        f.input.pause()
        assertEquals(1, f.failures)
    }

    @Test fun failedReleaseAllIsNotBlindlyReplayed() {
        val f = Fixture(owner)
        f.accept = { it != DesktopInputEvent.ReleaseAll }
        f.input.pause()
        f.input.pause()
        assertEquals(1, f.attempts.count { it == DesktopInputEvent.ReleaseAll })
        assertEquals(1, f.failures)
    }

    @Test fun invalidNormalizedPositionNeverReachesTransport() {
        val f = Fixture(owner)
        val before = f.attempts.size
        assertFalse(f.input.pointer(DesktopInputEvent.PointerMove(-1, 0)))
        assertFalse(f.input.pointer(DesktopInputEvent.PointerMove(0, 65536)))
        assertEquals(before, f.attempts.size)
    }
}
