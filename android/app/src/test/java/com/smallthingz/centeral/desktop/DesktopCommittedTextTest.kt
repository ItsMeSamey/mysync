package com.smallthingz.centeral.desktop

import android.view.KeyEvent
import org.junit.Assert.*
import org.junit.Test

class DesktopCommittedTextTest {
    private val owner = DesktopStreamOwner("account", 2, "desktop", 3)

    private class Fixture(owner: DesktopStreamOwner, text: Boolean = true, repeat: Boolean = true) {
        val events = mutableListOf<DesktopInputEvent>()
        var rejectBatch = false
        var failures = 0
        val input = DesktopRemoteInput(owner, object : DesktopInputSink {
            override fun trySend(owner: DesktopStreamOwner, event: DesktopInputEvent): Boolean {
                events.add(event)
                return true
            }
            override fun trySendBatch(owner: DesktopStreamOwner, events: List<DesktopInputEvent>): Boolean {
                if (rejectBatch) return false
                this@Fixture.events.addAll(events)
                return true
            }
        }, {}, { failures++ })
        init {
            input.updateCapabilities(text, repeat)
            input.updateContext(owner, true, true)
            input.setFocused(true)
            check(input.resume(owner))
        }
    }

    @Test fun emojiChunksPreserveSurrogatePairsAndProtocolBounds() {
        val emoji = String(Character.toChars(0x1f680))
        val original = emoji.repeat(129)
        val events = desktopTextEvents(original)!!.filterIsInstance<DesktopInputEvent.CommittedText>()
        assertEquals(2, events.size)
        assertEquals(512, events.first().text.toByteArray(Charsets.UTF_8).size)
        assertTrue(events.all { validDesktopTextPacket(it.text) })
        assertEquals(original, events.joinToString("") { it.text })
    }

    @Test fun malformedSurrogatesAndForbiddenControlsAreRejectedBeforeAdmission() {
        assertNull(desktopTextEvents(charArrayOf(0xd800.toChar()).concatToString()))
        assertNull(desktopTextEvents("ok" + 0x1b.toChar()))
        assertNull(desktopTextEvents("ok" + 0x85.toChar()))
        assertNull(desktopTextEvents("a".repeat(1025)))
        assertFalse(validDesktopTextPacket(""))
        assertFalse(validDesktopTextPacket("a".repeat(129)))
    }

    @Test fun newlinesAndTabUseOrderedKeyPairs() {
        val events = desktopTextEvents("a\r\nb\tc")!!
        assertEquals(
            listOf(
                DesktopInputEvent.CommittedText("a"),
                DesktopInputEvent.Key(28, DesktopInputEdge.Pressed),
                DesktopInputEvent.Key(28, DesktopInputEdge.Released),
                DesktopInputEvent.CommittedText("b"),
                DesktopInputEvent.Key(15, DesktopInputEdge.Pressed),
                DesktopInputEvent.Key(15, DesktopInputEdge.Released),
                DesktopInputEvent.CommittedText("c"),
            ),
            events,
        )
    }

    @Test fun atomicBatchFailureNeverPartiallyTypesAndRetiresConnection() {
        val f = Fixture(owner)
        f.rejectBatch = true
        assertFalse(f.input.commitText("x".repeat(200)))
        assertTrue(f.events.none { it is DesktopInputEvent.CommittedText })
        assertEquals(DesktopInputEvent.ReleaseAll, f.events.last())
        assertEquals(1, f.failures)
        assertFalse(f.input.resume(owner))
    }

    @Test fun unsupportedTextIsNotSentAndOwnerPauseRejectsLateCommit() {
        val f = Fixture(owner, text = false)
        assertFalse(f.input.canCommitText)
        assertFalse(f.input.commitText("text"))
        f.input.updateCapabilities(true, true)
        assertFalse(f.input.isActive())
        assertTrue(f.input.resume(owner))
        assertTrue(f.input.commitText("text"))
        f.input.pause()
        assertFalse(f.input.commitText("late"))
        assertEquals(listOf("text"), f.events.filterIsInstance<DesktopInputEvent.CommittedText>().map { it.text })
    }

    @Test fun repeatRequiresNegotiatedCapabilityAndAnAlreadyHeldKey() {
        val f = Fixture(owner)
        assertTrue(f.input.key(KeyEvent.KEYCODE_A, true, repeatCount = 1))
        assertTrue(f.events.none { it is DesktopInputEvent.KeyRepeat })
        f.input.key(KeyEvent.KEYCODE_A, true)
        f.input.key(KeyEvent.KEYCODE_A, true, repeatCount = 1)
        f.input.key(KeyEvent.KEYCODE_A, true, repeatCount = 2)
        f.input.key(KeyEvent.KEYCODE_A, false)
        assertEquals(listOf(30, 30), f.events.filterIsInstance<DesktopInputEvent.KeyRepeat>().map { it.code })
        val unsupported = Fixture(owner, repeat = false)
        unsupported.input.key(KeyEvent.KEYCODE_A, true)
        unsupported.input.key(KeyEvent.KEYCODE_A, true, repeatCount = 1)
        assertTrue(unsupported.events.none { it is DesktopInputEvent.KeyRepeat })
    }

    @Test fun editorTapCannotReleaseASeparatelyHeldPhysicalKey() {
        val f = Fixture(owner)
        f.input.key(KeyEvent.KEYCODE_ENTER, true)
        assertFalse(f.input.commitText("\n"))
        assertFalse(f.input.tapKey(KeyEvent.KEYCODE_ENTER))
        assertEquals(1, f.events.filterIsInstance<DesktopInputEvent.Key>().size)
    }
}
