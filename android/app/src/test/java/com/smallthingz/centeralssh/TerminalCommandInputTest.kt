package com.smallthingz.centeralssh

import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.input.TextFieldValue
import org.junit.Assert.*
import org.junit.Test

class TerminalCommandInputTest {
    @Test
    fun nativeEditsAndMultilinePasteStayDraftUntilOneExplicitSubmission() {
        val sent = mutableListOf<ByteArray>()
        val input = TerminalCommandInput({ sent += it; true }, { error("Unexpected EOF") })
        input.updateAvailability(true)
        input.edit(TextFieldValue("printf 'cafex'", TextRange(12)))
        val edited = TextFieldValue("printf 'café 🙂'\nprintf 'tail'", TextRange(9, 13))
        assertTrue(input.edit(edited))
        assertSame(edited, input.draft)
        assertFalse(input.sendBlankLine())
        assertTrue(sent.isEmpty())
        assertTrue(input.send())
        assertArrayEquals("printf 'café 🙂'\nprintf 'tail'\n".encodeToByteArray(), sent.single())
        assertEquals(TextFieldValue(), input.draft)
        // A second keyboard/IME submission sees the consumed draft, never a duplicate command.
        assertFalse(input.send())
        assertEquals(1, sent.size)
        assertTrue(input.edit(TextFieldValue("one\r\ntwo\rthree\n")))
        assertEquals(1, sent.size)
        assertTrue(input.send())
        assertArrayEquals("one\ntwo\nthree\n".encodeToByteArray(), sent.last())
        assertFalse(input.send())
        assertTrue(input.sendBlankLine()) // A deliberate empty response, separate from duplicate IME Send.
        assertArrayEquals(byteArrayOf(10), sent.last())
        assertFalse(input.send())
        assertEquals(3, sent.size)
    }

    @Test
    fun rejectedSubmissionRetainsExactTextSelectionAndCompositionForRetry() {
        var admit = false
        val attempts = mutableListOf<ByteArray>()
        val input = TerminalCommandInput({ attempts += it; admit }, { true })
        input.updateAvailability(true)
        val composing = TextFieldValue("printf 'café'", TextRange(7, 11), TextRange(8, 11))
        assertTrue(input.edit(composing))
        assertFalse(input.send())
        assertSame(composing, input.draft)
        assertNotNull(input.error)
        assertTrue(input.canSend)
        admit = true
        assertTrue(input.send())
        assertArrayEquals(attempts.first(), attempts.last())
        assertEquals(2, attempts.size)
        assertEquals(TextFieldValue(), input.draft)
        assertNull(input.error)
        admit = false
        val empty = input.draft
        assertFalse(input.sendBlankLine())
        assertSame(empty, input.draft)
        assertNotNull(input.error)
        admit = true
        assertTrue(input.sendBlankLine())
        assertArrayEquals(byteArrayOf(10), attempts.last())
        assertFalse(input.send())
    }

    @Test
    fun retainedOwnerSurvivesHostDetachmentButReplacementNeverReplaysOldDraft() {
        val sent = mutableListOf<String>()
        val retained = TerminalCommandInput({ sent += "old:" + it.decodeToString(); true }, { true })
        retained.updateAvailability(true)
        val draft = TextFieldValue("printf 'owned'", TextRange(3, 8))
        retained.edit(draft)
        retained.updateAvailability(false) // Old Activity host detaches; the session remains alive.
        assertFalse(retained.send())
        assertFalse(retained.edit(TextFieldValue("stale callback")))
        assertSame(draft, retained.draft)
        retained.updateAvailability(true)
        assertSame(draft, retained.draft)
        assertTrue(sent.isEmpty())
        retained.close()
        retained.updateAvailability(true)
        assertFalse(retained.send())
        assertFalse(retained.endInput())
        assertFalse(retained.sendBlankLine())
        val replacement = TerminalCommandInput({ sent += "new:" + it.decodeToString(); true }, { true })
        replacement.updateAvailability(true)
        assertEquals(TextFieldValue(), replacement.draft)
        assertFalse(replacement.send())
        replacement.edit(TextFieldValue("printf 'replacement'"))
        assertTrue(replacement.send())
        assertEquals(listOf("new:printf 'replacement'\n"), sent)
        assertSame(draft, retained.draft)
    }

    @Test
    fun endInputNeverSendsDraftAndOnlyAcceptedEmptyEofDisablesFurtherInput() {
        val sent = mutableListOf<ByteArray>()
        var eofCalls = 0
        var admitEof = false
        val input = TerminalCommandInput({ sent += it; true }, { eofCalls++; admitEof })
        input.updateAvailability(true)
        val draft = TextFieldValue("do not execute", TextRange(2, 6))
        input.edit(draft)
        assertFalse(input.canEndInput)
        assertFalse(input.endInput())
        assertSame(draft, input.draft)
        assertEquals(0, eofCalls)
        assertTrue(sent.isEmpty())
        assertEquals("Send or clear the command before ending input.", input.error)
        input.edit(TextFieldValue())
        assertFalse(input.endInput())
        assertFalse(input.inputEnded)
        assertTrue(input.canEndInput)
        admitEof = true
        assertTrue(input.endInput())
        assertTrue(input.inputEnded)
        assertFalse(input.canSend)
        assertFalse(input.canEndInput)
        assertFalse(input.endInput())
        assertFalse(input.sendBlankLine())
        assertFalse(input.edit(TextFieldValue("late command")))
        assertFalse(input.send())
        assertEquals(2, eofCalls)
        assertTrue(sent.isEmpty())
    }

    @Test
    fun oversizedPasteCannotReplaceOrTruncateAnExistingOwnedDraft() {
        val sent = mutableListOf<ByteArray>()
        val input = TerminalCommandInput({ sent += it; true }, { true })
        input.updateAvailability(true)
        val kept = TextFieldValue("printf 'kept'", TextRange(1, 5))
        input.edit(kept)
        // UTF-8 bytes, rather than UTF-16 character count, must fit the existing writer budget.
        assertFalse(input.edit(TextFieldValue("🙂".repeat(262_144))))
        assertSame(kept, input.draft)
        assertNotNull(input.error)
        assertTrue(sent.isEmpty())
        assertTrue(input.send())
        assertArrayEquals("printf 'kept'\n".encodeToByteArray(), sent.single())
    }
}
