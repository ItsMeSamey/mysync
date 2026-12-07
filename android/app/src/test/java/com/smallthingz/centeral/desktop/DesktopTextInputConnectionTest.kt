package com.smallthingz.centeral.desktop

import android.view.KeyEvent
import android.view.SurfaceView
import android.view.inputmethod.EditorInfo
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [34])
class DesktopTextInputConnectionTest {
    private class Fixture {
        val owner = DesktopStreamOwner("account", 2, "desktop", 3)
        val events = mutableListOf<DesktopInputEvent>()
        var current = true
        val input = DesktopRemoteInput(owner, object : DesktopInputSink {
            override fun trySend(owner: DesktopStreamOwner, event: DesktopInputEvent): Boolean {
                events.add(event)
                return true
            }
            override fun trySendBatch(owner: DesktopStreamOwner, events: List<DesktopInputEvent>): Boolean {
                this@Fixture.events.addAll(events)
                return true
            }
        }, {}, {})
        val connection: DesktopTextInputConnection
        init {
            input.updateCapabilities(true, true)
            input.updateContext(owner, true, true)
            input.setFocused(true)
            check(input.resume(owner))
            connection = DesktopTextInputConnection(SurfaceView(RuntimeEnvironment.getApplication()), input) { current }
        }
        fun text(): List<String> = events.filterIsInstance<DesktopInputEvent.CommittedText>().map { it.text }
    }

    @Test fun compositionRemainsLocalUntilReplacementCommit() {
        val f = Fixture()
        try {
            assertTrue(f.connection.setComposingText("draft", 1))
            assertTrue(f.text().isEmpty())
            assertTrue(f.connection.commitText("\u03bb\u4e2d", 1))
            assertEquals(listOf("\u03bb\u4e2d"), f.text())
            assertEquals("", f.connection.editable.toString())
            assertTrue(f.connection.finishComposingText())
            assertEquals(1, f.text().size)
        } finally { f.connection.closeConnection() }
    }

    @Test fun finishCommitsPendingCompositionExactlyOnce() {
        val f = Fixture()
        try {
            f.connection.setComposingText("abc", 1)
            assertTrue(f.connection.finishComposingText())
            assertTrue(f.connection.finishComposingText())
            assertEquals(listOf("abc"), f.text())
        } finally { f.connection.closeConnection() }
    }

    @Test fun closeDiscardsCompositionInsteadOfImplicitlyCommittingIt() {
        val f = Fixture()
        f.connection.setComposingText("not sent", 1)
        f.connection.closeConnection()
        assertTrue(f.text().isEmpty())
        assertEquals("", f.connection.editable.toString())
        assertFalse(f.connection.commitText("late", 1))
        assertFalse(f.connection.finishComposingText())
    }

    @Test fun pausePermanentlyInvalidatesOldConnectionEvenAfterResume() {
        val f = Fixture()
        try {
            f.connection.setComposingText("old", 1)
            f.input.pause()
            assertTrue(f.input.resume(f.owner))
            assertFalse(f.connection.commitText("late", 1))
            assertTrue(f.text().isEmpty())
            assertEquals("", f.connection.editable.toString())
        } finally { f.connection.closeConnection() }
    }

    @Test fun backspaceEditsUncommittedCompositionByCodePoint() {
        val f = Fixture()
        try {
            f.connection.setComposingText("a" + String(Character.toChars(0x1f680)), 1)
            assertTrue(f.connection.sendKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_DEL)))
            assertTrue(f.connection.sendKeyEvent(KeyEvent(KeyEvent.ACTION_UP, KeyEvent.KEYCODE_DEL)))
            assertEquals("a", f.connection.editable.toString())
            assertTrue(f.connection.finishComposingText())
            assertEquals(listOf("a"), f.text())
            assertTrue(f.events.none { it is DesktopInputEvent.Key })
        } finally { f.connection.closeConnection() }
    }

    @Test fun backspaceOnAsciiCompositionActuallyDeletesLastCharacter() {
        val f = Fixture()
        try {
            f.connection.setComposingText("abc", 1)
            f.connection.sendKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_DEL))
            f.connection.sendKeyEvent(KeyEvent(KeyEvent.ACTION_UP, KeyEvent.KEYCODE_DEL))
            f.connection.finishComposingText()
            assertEquals(listOf("ab"), f.text())
        } finally { f.connection.closeConnection() }
    }

    @Test fun imeDeleteSurroundingTextEditsTheLocalComposition() {
        val f = Fixture()
        try {
            assertTrue(f.connection.setComposingText("abc", 1))
            assertTrue(f.connection.deleteSurroundingText(1, 0))
            assertEquals("ab", f.connection.editable.toString())
            assertTrue(f.text().isEmpty())
            assertTrue(f.events.none { it is DesktopInputEvent.Key })
            assertTrue(f.connection.finishComposingText())
            assertEquals(listOf("ab"), f.text())
        } finally { f.connection.closeConnection() }
    }

    @Test fun imeDeleteCodePointsKeepsSupplementaryCharactersWhole() {
        val f = Fixture()
        try {
            val rocket = String(Character.toChars(0x1f680))
            assertTrue(f.connection.setComposingText("a${rocket}b", 1))
            assertTrue(f.connection.setSelection(3, 3))
            assertFalse(f.connection.deleteSurroundingText(1, 0))
            assertEquals("a${rocket}b", f.connection.editable.toString())
            assertTrue(f.connection.deleteSurroundingTextInCodePoints(1, 1))
            assertEquals("a", f.connection.editable.toString())
            assertTrue(f.connection.finishComposingText())
            assertEquals(listOf("a"), f.text())
            assertTrue(f.events.none { it is DesktopInputEvent.Key })
        } finally { f.connection.closeConnection() }
    }

    @Test fun imeDeleteAroundSelectionRetainsSelectedDraftAndSelectionDirection() {
        val f = Fixture()
        try {
            assertTrue(f.connection.setComposingText("abcde", 1))
            assertTrue(f.connection.setSelection(4, 2))
            assertTrue(f.connection.deleteSurroundingText(1, 1))
            assertEquals("acd", f.connection.editable.toString())
            assertEquals(3, android.text.Selection.getSelectionStart(f.connection.editable))
            assertEquals(1, android.text.Selection.getSelectionEnd(f.connection.editable))
            assertTrue(f.connection.finishComposingText())
            assertEquals(listOf("acd"), f.text())
        } finally { f.connection.closeConnection() }
    }

    @Test fun unsupportedRegionAndActionDoNotAlterOrCommitComposition() {
        val f = Fixture()
        try {
            f.connection.setComposingText("abcd", 1)
            assertFalse(f.connection.setComposingRegion(1, 3))
            assertFalse(f.connection.performEditorAction(EditorInfo.IME_ACTION_PREVIOUS))
            assertFalse(f.connection.sendKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_HOME)))
            assertEquals("abcd", f.connection.editable.toString())
            assertTrue(f.text().isEmpty())
        } finally { f.connection.closeConnection() }
    }

    @Test fun arbitraryReplaceTextCannotMutateActiveOrStaleConnection() {
        val f = Fixture()
        f.connection.setComposingText("old", 1)
        assertFalse(f.connection.replaceText(0, 3, "new", 1, null))
        assertEquals("old", f.connection.editable.toString())
        f.connection.closeConnection()
        assertFalse(f.connection.replaceText(0, 0, "late", 1, null))
        assertEquals("", f.connection.editable.toString())
        assertTrue(f.text().isEmpty())
    }

    @Test fun emptyLocalEditorDeletionUsesBoundedRemoteKeyPairs() {
        val f = Fixture()
        try {
            assertTrue(f.connection.deleteSurroundingText(1, 1))
            assertEquals(
                listOf(
                    DesktopInputEvent.Key(14, DesktopInputEdge.Pressed),
                    DesktopInputEvent.Key(14, DesktopInputEdge.Released),
                    DesktopInputEvent.Key(111, DesktopInputEdge.Pressed),
                    DesktopInputEvent.Key(111, DesktopInputEdge.Released),
                ),
                f.events.filterIsInstance<DesktopInputEvent.Key>(),
            )
            assertFalse(f.connection.deleteSurroundingText(100, 0))
        } finally { f.connection.closeConnection() }
    }

    @Test fun changedGenerationCannotCommitTheOldDraft() {
        val f = Fixture()
        try {
            f.connection.setComposingText("old", 1)
            f.current = false
            assertFalse(f.connection.commitText("late", 1))
            assertFalse(f.connection.finishComposingText())
            assertTrue(f.text().isEmpty())
        } finally { f.connection.closeConnection() }
    }
}
