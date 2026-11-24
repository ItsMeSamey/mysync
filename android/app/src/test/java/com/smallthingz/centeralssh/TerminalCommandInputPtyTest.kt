package com.smallthingz.centeralssh

import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.input.TextFieldValue
import org.junit.Assert.*
import org.junit.Test

/** PTY editor semantics only; the bridge/transport wiring is qualified separately. */
class TerminalCommandInputPtyTest {
    private class Fixture {
        var admit = true
        var controlDCalls = 0
        val attempts = mutableListOf<ByteArray>()
        val written = mutableListOf<ByteArray>()
        val input = TerminalCommandInput(
            sendBytes = ::queue,
            endStream = {
                controlDCalls++
                queue(byteArrayOf(4))
            },
            closesInput = false,
        )

        private fun queue(bytes: ByteArray): Boolean {
            attempts += bytes.copyOf()
            if (admit) written += bytes.copyOf()
            return admit
        }
    }

    @Test fun acceptedControlDLeavesTheEditorOpenForLaterCommandsAndFurtherControlD() {
        val f = Fixture()
        f.input.updateAvailability(true)
        assertFalse(f.input.closesInput)
        assertTrue(f.input.endInput())
        assertArrayEquals(byteArrayOf(4), f.written.single())
        assertEquals(1, f.controlDCalls)
        assertFalse(f.input.inputEnded)
        assertTrue(f.input.canEndInput)
        assertTrue(f.input.canSendBlankLine)
        assertNull(f.input.error)

        val later = TextFieldValue("printf 'after Ctrl-D'", TextRange(7, 12))
        assertTrue(f.input.edit(later))
        assertSame(later, f.input.draft)
        assertTrue(f.input.canSend)
        assertTrue(f.input.send())
        assertArrayEquals("printf 'after Ctrl-D'\n".encodeToByteArray(), f.written[1])
        assertEquals(TextFieldValue(), f.input.draft)
        assertFalse(f.input.inputEnded)

        assertTrue(f.input.endInput())
        assertTrue(f.input.endInput())
        assertEquals(3, f.controlDCalls)
        assertEquals(4, f.written.size)
        assertArrayEquals(byteArrayOf(4), f.written[2])
        assertArrayEquals(byteArrayOf(4), f.written[3])
        assertFalse(f.input.inputEnded)
        assertTrue(f.input.canEndInput)
    }

    @Test fun nonemptyControlDAndRejectedCommandPreserveExactSelectionAndComposition() {
        val f = Fixture()
        f.input.updateAvailability(true)
        val composing = TextFieldValue("printf 'draft'", TextRange(2, 9), TextRange(7, 12))
        assertTrue(f.input.edit(composing))

        assertFalse(f.input.canEndInput)
        assertFalse(f.input.endInput())
        assertEquals("Send or clear the command before sending Ctrl-D.", f.input.error)
        assertSame(composing, f.input.draft)
        assertEquals(composing.selection, f.input.draft.selection)
        assertEquals(composing.composition, f.input.draft.composition)
        assertEquals(0, f.controlDCalls)
        assertTrue(f.attempts.isEmpty())
        assertTrue(f.written.isEmpty())

        f.admit = false
        assertFalse(f.input.send())
        assertSame(composing, f.input.draft)
        assertEquals(composing.selection, f.input.draft.selection)
        assertEquals(composing.composition, f.input.draft.composition)
        assertFalse(f.input.inputEnded)
        assertTrue(f.input.canSend)
        assertTrue(f.written.isEmpty())
        assertArrayEquals("printf 'draft'\n".encodeToByteArray(), f.attempts.single())

        f.admit = true
        assertTrue(f.input.send())
        assertEquals(0, f.controlDCalls)
        assertArrayEquals(f.attempts.first(), f.written.single())
        assertEquals(TextFieldValue(), f.input.draft)
        assertFalse(f.input.inputEnded)
        assertNull(f.input.error)
    }

    @Test fun rejectedControlDKeepsTheEmptyDraftAndAllowsAnExplicitRetry() {
        val f = Fixture()
        f.input.updateAvailability(true)
        val empty = TextFieldValue("", TextRange.Zero)
        assertTrue(f.input.edit(empty))
        val retained = f.input.draft
        assertEquals(empty, retained)
        f.admit = false

        assertFalse(f.input.endInput())
        assertSame(retained, f.input.draft)
        assertFalse(f.input.inputEnded)
        assertTrue(f.input.canEndInput)
        assertEquals("Ctrl-D could not be queued. Try again if the connection is still open.", f.input.error)
        assertEquals(1, f.controlDCalls)
        assertArrayEquals(byteArrayOf(4), f.attempts.single())
        assertTrue(f.written.isEmpty())

        f.admit = true
        assertTrue(f.input.endInput())
        assertSame(retained, f.input.draft)
        assertFalse(f.input.inputEnded)
        assertTrue(f.input.canEndInput)
        assertEquals(2, f.controlDCalls)
        assertEquals(2, f.attempts.size)
        assertArrayEquals(byteArrayOf(4), f.written.single())
        assertNull(f.input.error)
        assertTrue(f.input.edit(TextFieldValue("still editable")))
    }

    @Test fun unavailableOrClosedPtyInputRejectsAllWritesAndPreservesItsExactDraft() {
        val drafts = listOf(
            TextFieldValue(),
            TextFieldValue("keep draft", TextRange(1, 5), TextRange(2, 6)),
        )
        for (draft in drafts) {
            for (close in listOf(false, true)) {
                val f = Fixture()
                f.input.updateAvailability(true)
                assertTrue(f.input.edit(draft))
                val retained = f.input.draft
                assertEquals(draft, retained)
                if (close) {
                    f.input.close()
                    f.input.updateAvailability(true)
                } else {
                    f.input.updateAvailability(false)
                }

                assertFalse(f.input.available)
                assertFalse(f.input.canSend)
                assertFalse(f.input.canEndInput)
                assertFalse(f.input.canSendBlankLine)
                assertFalse(f.input.endInput())
                assertFalse(f.input.send())
                assertFalse(f.input.sendBlankLine())
                assertFalse(f.input.edit(TextFieldValue("stale callback")))
                assertSame(retained, f.input.draft)
                assertEquals(draft.selection, f.input.draft.selection)
                assertEquals(draft.composition, f.input.draft.composition)
                assertFalse(f.input.inputEnded)
                assertEquals(0, f.controlDCalls)
                assertTrue(f.attempts.isEmpty())
                assertTrue(f.written.isEmpty())
            }
        }
    }
}
