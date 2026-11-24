package com.smallthingz.centeralssh

import android.app.Activity
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.os.Looper
import android.text.InputType
import android.view.KeyCharacterMap
import android.view.KeyEvent
import android.view.View
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputMethodManager
import android.widget.EditText
import android.widget.LinearLayout
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.Implementation
import org.robolectric.annotation.Implements
import org.robolectric.annotation.LooperMode
import org.robolectric.shadows.ShadowInputMethodManager

/**
 * Host-side editor and ownership regressions. These do not establish physical IME,
 * hardware keymap, WebView/xterm delivery, accessibility service, or compositor behavior.
 */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], shadows = [NativeTerminalInputViewTest.ServedInputMethodManager::class])
@LooperMode(LooperMode.Mode.PAUSED)
class NativeTerminalInputViewTest {
    // Robolectric's default isActive(View) always returns false. Model the served editor
    // through public showSoftInput calls so ownership actually transfers between views.
    @Implements(InputMethodManager::class)
    class ServedInputMethodManager : ShadowInputMethodManager() {
        private var servedView: View? = null

        @Implementation
        override fun showSoftInput(view: View, flags: Int): Boolean {
            if (!view.isAttachedToWindow || !view.hasWindowFocus() || !view.hasFocus()) return false
            servedView = view
            return super.showSoftInput(view, flags)
        }

        @Implementation
        override fun isActive(view: View): Boolean = servedView === view
    }

    private data class Delivery(
        val lease: TerminalInputLease,
        val id: Long,
        val action: TerminalInputAction,
    )

    private class Harness(
        maxActions: Int = 64,
        var autoAcknowledge: Boolean = true,
    ) : AutoCloseable {
        val owner = Robolectric.buildActivity(Activity::class.java).setup()
        val activity = owner.get()
        val sent = mutableListOf<Delivery>()
        val queue = TerminalInputQueue(::dispatch, maxActions = maxActions)
        val host = Any()
        val lease = requireNotNull(queue.updateHost(host, true))
        val input = TerminalInteractiveInput(queue).also { it.bindLease(lease) }
        val view = NativeTerminalInputView(activity)
        val focusSink = EditText(activity)
        val layout = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            addView(view)
            addView(focusSink)
        }

        init {
            activity.setContentView(layout)
            view.bind(input, lease, true)
            assertTrue(view.requestFocus())
            owner.windowFocusChanged(true)
            shadowOf(Looper.getMainLooper()).idle()
            assertTrue(view.isAttachedToWindow)
            assertTrue(view.hasWindowFocus())
            assertTrue(view.hasFocus())
        }

        val actions: List<TerminalInputAction> get() = sent.map { it.action }

        private fun dispatch(
            lease: TerminalInputLease,
            id: Long,
            action: TerminalInputAction,
        ): Boolean {
            sent += Delivery(lease, id, action)
            if (autoAcknowledge) queue.acknowledge(lease, id, TerminalInputResult.Accepted)
            return true
        }

        fun connection(): InputConnection =
            requireNotNull(view.onCreateInputConnection(EditorInfo()))

        fun accept(delivery: Delivery = sent.last()) =
            queue.acknowledge(delivery.lease, delivery.id, TerminalInputResult.Accepted)

        override fun close() {
            view.bind(input, null, false)
            queue.close()
            owner.close()
        }
    }

    private fun withHarness(
        maxActions: Int = 64,
        autoAcknowledge: Boolean = true,
        block: (Harness) -> Unit,
    ) {
        Harness(maxActions, autoAcknowledge).use(block)
    }

    private fun key(
        code: Int,
        action: Int = KeyEvent.ACTION_DOWN,
        repeat: Int = 0,
        meta: Int = 0,
    ) = KeyEvent(1L, 2L, action, code, repeat, meta)

    // Public Android KeyEvent.getUnicodeChar(int) is intentionally overridable.
    // This isolates native adapter semantics from Robolectric's virtual keyboard map.
    private class UnicodeKey(
        code: Int,
        private val unicode: Int,
        meta: Int = 0,
        action: Int = KeyEvent.ACTION_DOWN,
    ) : KeyEvent(1L, 2L, action, code, 0, meta) {
        override fun getUnicodeChar(metaState: Int): Int = unicode
    }

    @Test
    fun editorExposesVisibleCompositionAndDisablesFullscreenImeExtraction() = withHarness { h ->
        val info = EditorInfo()
        assertNotNull(h.view.onCreateInputConnection(info))
        assertTrue(h.view.isShown)
        assertTrue(h.view.isFocusable)
        assertTrue(h.view.contentDescription.toString().contains("Terminal input"))
        assertEquals(InputType.TYPE_CLASS_TEXT, info.inputType and InputType.TYPE_MASK_CLASS)
        assertTrue(info.imeOptions and EditorInfo.IME_FLAG_NO_EXTRACT_UI != 0)
        assertTrue(info.imeOptions and EditorInfo.IME_FLAG_NO_FULLSCREEN != 0)
        assertEquals(emptyList<TerminalInputAction>(), h.actions)
    }

    @Test
    fun repeatedCompositionPreviewsCommitOnlyFinalUnicodeOnce() = withHarness { h ->
        val ic = h.connection()
        assertTrue(ic.setComposingText("n", 1))
        assertTrue(ic.setComposingText("ni", 1))
        assertTrue(ic.setComposingText("\u4F60", 1))
        assertEquals("\u4F60", h.view.text.toString())
        assertTrue(h.actions.isEmpty())
        assertTrue(ic.commitText("\u4F60\u597D\uD83D\uDE00", 1))
        assertEquals(listOf(TerminalInputAction.Commit("\u4F60\u597D\uD83D\uDE00")), h.actions)
        assertEquals("", h.view.text.toString())
        assertTrue(ic.finishComposingText())
        assertEquals(1, h.actions.size)
    }

    @Test
    fun finishCompositionCommitsPreviewOnceAndRepeatedFinishDoesNothing() = withHarness { h ->
        val ic = h.connection()
        assertTrue(ic.setComposingText("caf\u00E9", 1))
        assertTrue(ic.finishComposingText())
        assertTrue(ic.finishComposingText())
        assertEquals(listOf(TerminalInputAction.Commit("caf\u00E9")), h.actions)
        assertEquals("", h.view.text.toString())
    }

    @Test
    fun emptyComposingReplacementCancelsPreviewWithoutSendingIt() = withHarness { h ->
        val ic = h.connection()
        assertTrue(ic.setComposingText("unfinished", 1))
        assertTrue(ic.setComposingText("", 1))
        assertTrue(ic.finishComposingText())
        assertEquals("", h.view.text.toString())
        assertTrue(h.actions.isEmpty())
    }

    @Test
    fun closeConnectionCancelsCompositionBeforeSuperclassFinishCanSubmitIt() = withHarness { h ->
        val old = h.connection()
        assertTrue(old.setComposingText("must not send", 1))
        old.closeConnection()
        old.closeConnection()
        assertFalse(old.finishComposingText())
        assertFalse(old.commitText("late callback", 1))
        assertEquals("", h.view.text.toString())
        assertTrue(h.actions.isEmpty())
        assertNotNull(h.input.error)
        assertTrue(h.connection().commitText("new connection", 1))
        assertEquals(listOf(TerminalInputAction.Commit("new connection")), h.actions)
    }

    @Test
    fun retiredConnectionCannotReadOrMutateTheSuccessorDraft() = withHarness { h ->
        val old = h.connection()
        assertTrue(old.setComposingText("old preview", 1))
        val replacementLease = requireNotNull(h.queue.updateHost(Any(), true))
        h.input.bindLease(replacementLease)
        h.view.bind(h.input, replacementLease, true)
        val current = h.connection()
        assertTrue(current.setComposingText("successor preview", 1))

        assertFalse(old.commitText("stale append", 1))
        assertFalse(old.setComposingText("stale replacement", 1))
        assertFalse(old.deleteSurroundingText(1, 0))
        assertNull(old.getTextBeforeCursor(100, 0))
        assertNull((old as BaseInputConnection).editable)
        old.clearMetaKeyStates(KeyEvent.META_CTRL_ON)
        old.getCursorCapsMode(InputType.TYPE_TEXT_FLAG_CAP_SENTENCES)
        old.closeConnection()
        assertEquals("successor preview", h.view.text.toString())
        assertTrue(h.actions.isEmpty())
        assertTrue(current.commitText("successor commit", 1))
        assertEquals(listOf(TerminalInputAction.Commit("successor commit")), h.actions)
    }

    @Test
    fun supersededConnectionInSameViewCannotFlushCurrentComposition() = withHarness { h ->
        val old = h.connection()
        assertTrue(old.setComposingText("old", 1))
        val current = h.connection()
        assertTrue(current.setComposingText("current", 1))
        assertFalse(old.finishComposingText())
        old.closeConnection()
        assertEquals("current", h.view.text.toString())
        assertTrue(h.actions.isEmpty())
        assertTrue(current.finishComposingText())
        assertEquals(listOf(TerminalInputAction.Commit("current")), h.actions)
    }

    @Test
    fun focusLossCancelsPreeditAndInvalidatesItsConnection() = withHarness { h ->
        val old = h.connection()
        assertTrue(old.setComposingText("preedit", 1))
        h.input.toggleCtrl()
        assertTrue(h.focusSink.requestFocus())
        assertFalse(h.view.hasFocus())
        assertEquals("", h.view.text.toString())
        assertFalse(h.input.ctrl)
        assertFalse(old.commitText("late", 1))
        assertFalse(old.finishComposingText())
        assertTrue(h.actions.isEmpty())
    }

    @Test
    fun windowFocusLossInvalidatesInputEvenWhenViewStillOwnsFocus() = withHarness { h ->
        val old = h.connection()
        assertTrue(old.setComposingText("preedit", 1))
        h.owner.windowFocusChanged(false)
        assertTrue(h.view.hasFocus())
        assertFalse(h.view.hasWindowFocus())
        assertEquals("", h.view.text.toString())
        assertFalse(old.commitText("late", 1))
        assertNull(h.view.onCreateInputConnection(EditorInfo()))
        assertTrue(h.actions.isEmpty())
    }

    @Test
    fun detachInvalidatesCompositionAndCannotSendIntoRetainedSession() = withHarness { h ->
        val old = h.connection()
        assertTrue(old.setComposingText("preedit", 1))
        h.layout.removeView(h.view)
        assertFalse(h.view.isAttachedToWindow)
        assertFalse(old.commitText("late", 1))
        assertEquals("", h.view.text.toString())
        assertTrue(h.actions.isEmpty())
    }

    @Test
    fun releasingServedEditorHidesImeAndRetiresCompositionWithoutSending() = withHarness { h ->
        val manager = h.activity.getSystemService(Context.INPUT_METHOD_SERVICE) as InputMethodManager
        val connection = h.connection()
        assertTrue(connection.setComposingText("unfinished", 1))
        assertTrue(manager.showSoftInput(h.view, InputMethodManager.SHOW_IMPLICIT))
        assertTrue(manager.isActive(h.view))
        assertTrue(shadowOf(manager).isSoftInputVisible)

        h.view.releaseInput(h.input)
        h.view.releaseInput(h.input)
        assertFalse(shadowOf(manager).isSoftInputVisible)
        assertFalse(h.view.hasFocus())
        assertFalse(h.view.isEnabled)
        assertNull(h.view.onCreateInputConnection(EditorInfo()))
        assertFalse(connection.finishComposingText())
        assertFalse(connection.commitText("late", 1))
        assertEquals("", h.view.text.toString())
        assertTrue(h.actions.isEmpty())
    }

    @Test
    fun retiringOldEditorLeavesServedSuccessorImeFocusAndCompositionIntact() = withHarness { h ->
        val manager = h.activity.getSystemService(Context.INPUT_METHOD_SERVICE) as InputMethodManager
        val oldConnection = h.connection()
        assertTrue(manager.showSoftInput(h.view, InputMethodManager.SHOW_IMPLICIT))
        val nextLease = requireNotNull(h.queue.updateHost(Any(), true))
        h.input.bindLease(nextLease)
        val nextView = NativeTerminalInputView(h.activity)
        h.layout.addView(nextView)
        nextView.bind(h.input, nextLease, true)
        assertTrue(nextView.requestFocus())
        assertTrue(manager.showSoftInput(nextView, InputMethodManager.SHOW_IMPLICIT))
        val nextConnection = requireNotNull(nextView.onCreateInputConnection(EditorInfo()))
        assertTrue(nextConnection.setComposingText("successor", 1))
        assertTrue(manager.isActive(nextView))
        assertFalse(manager.isActive(h.view))

        h.view.releaseInput(h.input)
        h.layout.removeView(h.view)
        oldConnection.closeConnection()
        assertTrue(shadowOf(manager).isSoftInputVisible)
        assertTrue(nextView.hasFocus())
        assertEquals("successor", nextView.text.toString())
        assertTrue(nextConnection.commitText("successor", 1))
        assertEquals(listOf(TerminalInputAction.Commit("successor")), h.actions)
    }

    @Test
    fun staleReleaseCannotRetireReboundViewOrDismissItsIme() = withHarness { h ->
        val manager = h.activity.getSystemService(Context.INPUT_METHOD_SERVICE) as InputMethodManager
        val nextLease = requireNotNull(h.queue.updateHost(Any(), true))
        val replacement = TerminalInteractiveInput(h.queue).also { it.bindLease(nextLease) }
        h.view.bind(replacement, nextLease, true)
        val connection = h.connection()
        assertTrue(connection.setComposingText("replacement", 1))
        assertTrue(manager.showSoftInput(h.view, InputMethodManager.SHOW_IMPLICIT))

        h.view.releaseInput(h.input)
        assertTrue(h.view.isEnabled)
        assertTrue(h.view.hasFocus())
        assertTrue(shadowOf(manager).isSoftInputVisible)
        assertEquals("replacement", h.view.text.toString())
        assertTrue(connection.commitText("replacement", 1))
        assertEquals(listOf(TerminalInputAction.Commit("replacement")), h.actions)
    }

    @Test
    fun dispatchGuardRevocationBlocksAlreadyCreatedInputConnection() = withHarness { h ->
        val ic = h.connection()
        h.view.isCurrent = { false }
        assertFalse(ic.commitText("stale host", 1))
        assertFalse(ic.sendKeyEvent(key(KeyEvent.KEYCODE_ENTER)))
        assertFalse(h.view.paste("stale paste"))
        assertTrue(h.actions.isEmpty())
    }

    @Test
    fun localCodePointDeletionDoesNotSendRemoteBackspaceOrSplitEmoji() = withHarness { h ->
        val ic = h.connection()
        // Seed a local editor fragment; an IME commit would transfer its ownership.
        h.view.setText("a\uD83D\uDE00")
        h.view.setSelection(h.view.text.length)
        assertTrue(ic.deleteSurroundingTextInCodePoints(1, 0))
        assertEquals("a", h.view.text.toString())
        assertTrue(h.actions.isEmpty())
    }

    @Test
    fun hardwareBackspaceEditsLocalEmojiBeforeSendingAnyRemoteDeletion() = withHarness { h ->
        val ic = h.connection()
        assertTrue(ic.setComposingText("a\uD83D\uDE00", 1))
        assertTrue(ic.sendKeyEvent(key(KeyEvent.KEYCODE_DEL)))
        assertTrue(ic.sendKeyEvent(key(KeyEvent.KEYCODE_DEL, action = KeyEvent.ACTION_UP)))
        assertEquals("a", h.view.text.toString())
        assertTrue(h.actions.isEmpty())
    }

    @Test
    fun emptyEditorDeletionUsesOrderedRemoteKeysWithoutLocalText() = withHarness { h ->
        val ic = h.connection()
        assertTrue(ic.deleteSurroundingText(2, 1))
        assertEquals(
            listOf(
                TerminalInputAction.Key("Backspace", 8),
                TerminalInputAction.Key("Backspace", 8),
                TerminalInputAction.Key("Delete", 46),
            ),
            h.actions,
        )
        assertEquals("", h.view.text.toString())
    }

    @Test
    fun deletionRequestIsAtomicWhenOnlyOneQueueSlotIsFree() =
        withHarness(maxActions = 2, autoAcknowledge = false) { h ->
            val ic = h.connection()
            assertTrue(h.input.commit(h.lease, "owned"))
            assertEquals(1, h.queue.state.pending)
            assertFalse(ic.deleteSurroundingText(2, 0))
            assertEquals(1, h.queue.state.pending)
            assertEquals(listOf(TerminalInputAction.Commit("owned")), h.actions)
            h.accept()
            assertEquals(0, h.queue.state.pending)
            assertEquals(1, h.actions.size)
        }

    @Test
    fun invalidAndOversizedDeletionRequestsHaveNoPartialEffect() = withHarness { h ->
        val ic = h.connection()
        assertFalse(ic.deleteSurroundingText(-1, 0))
        assertFalse(ic.deleteSurroundingTextInCodePoints(0, -1))
        assertFalse(ic.deleteSurroundingText(33, 0))
        assertFalse(ic.deleteSurroundingTextInCodePoints(16, 17))
        assertTrue(h.actions.isEmpty())
        assertEquals(0, h.queue.state.pending)
    }

    @Test
    fun hardwareRepeatSendsOneActionPerDownAndNoneOnRelease() = withHarness { h ->
        val ic = h.connection()
        assertTrue(ic.sendKeyEvent(key(KeyEvent.KEYCODE_DPAD_LEFT)))
        assertTrue(ic.sendKeyEvent(key(KeyEvent.KEYCODE_DPAD_LEFT, repeat = 1)))
        assertTrue(ic.sendKeyEvent(key(KeyEvent.KEYCODE_DPAD_LEFT, action = KeyEvent.ACTION_UP)))
        assertEquals(
            listOf(
                TerminalInputAction.Key("ArrowLeft", 37),
                TerminalInputAction.Key("ArrowLeft", 37, repeat = true),
            ),
            h.actions,
        )
    }

    @Test
    fun ctrlSpaceSurvivesZeroUnicodeResultAsATerminalKey() = withHarness { h ->
        val ic = h.connection()
        assertTrue(ic.sendKeyEvent(UnicodeKey(KeyEvent.KEYCODE_SPACE, 0, KeyEvent.META_CTRL_ON)))
        assertEquals(listOf(TerminalInputAction.Key(" ", 32, ctrl = true)), h.actions)
    }

    @Test
    fun deadKeyPreviewCombinesWithNextCharacterWithoutSendingAccentFirst() = withHarness { h ->
        val ic = h.connection()
        val acute = KeyCharacterMap.COMBINING_ACCENT or 0x00B4
        assertTrue(ic.sendKeyEvent(UnicodeKey(KeyEvent.KEYCODE_APOSTROPHE, acute)))
        assertTrue(h.actions.isEmpty())
        assertTrue(h.view.text.isNotEmpty())
        assertTrue(ic.sendKeyEvent(UnicodeKey(KeyEvent.KEYCODE_E, 'e'.code)))
        assertEquals(listOf(TerminalInputAction.Commit("\u00E9")), h.actions)
        assertEquals("", h.view.text.toString())
    }

    @Test
    fun deletingDeadAccentLocallyDoesNotApplyItToTheNextHardwareCharacter() = withHarness { h ->
        val ic = h.connection()
        val acute = KeyCharacterMap.COMBINING_ACCENT or 0x00B4
        assertTrue(ic.sendKeyEvent(UnicodeKey(KeyEvent.KEYCODE_APOSTROPHE, acute)))
        assertTrue(ic.deleteSurroundingTextInCodePoints(1, 0))
        assertEquals("", h.view.text.toString())
        assertTrue(h.actions.isEmpty())
        assertTrue(ic.sendKeyEvent(UnicodeKey(KeyEvent.KEYCODE_E, 'e'.code)))
        assertEquals(listOf(TerminalInputAction.Commit("e")), h.actions)
    }

    @Test
    fun ordinaryMulticharacterCommitIsNotAnExplicitPaste() = withHarness { h ->
        val ic = h.connection()
        assertTrue(ic.commitText("one\ntwo", 1))
        assertTrue(h.view.paste("three\nfour"))
        assertEquals(
            listOf(
                TerminalInputAction.Commit("one\rtwo"),
                TerminalInputAction.Paste("three\nfour"),
            ),
            h.actions,
        )
    }

    @Test
    fun terminalKeysAndPasteWaitForActualCompositionCommit() = withHarness { h ->
        val ic = h.connection()
        assertTrue(ic.setComposingText("ni", 1))
        assertFalse(h.view.sendKey(TerminalInputAction.Key("ArrowLeft", 37)))
        assertFalse(h.view.paste("clipboard"))
        assertEquals("ni", h.view.text.toString())
        assertTrue(h.actions.isEmpty())
        assertNotNull(h.input.error)
        assertTrue(ic.commitText("\u4F60", 1))
        assertTrue(h.view.sendKey(TerminalInputAction.Key("ArrowLeft", 37)))
        assertEquals(
            listOf(TerminalInputAction.Commit("\u4F60"), TerminalInputAction.Key("ArrowLeft", 37)),
            h.actions,
        )
    }

    @Test
    fun escapeCancelsLocalCompositionAndSendsOnlyEscape() = withHarness { h ->
        val ic = h.connection()
        assertTrue(ic.setComposingText("cancel me", 1))
        assertTrue(ic.sendKeyEvent(key(KeyEvent.KEYCODE_ESCAPE)))
        assertEquals("", h.view.text.toString())
        assertEquals(listOf(TerminalInputAction.Key("Escape", 27)), h.actions)
        assertTrue(ic.finishComposingText())
        assertEquals(1, h.actions.size)
    }

    @Test
    fun fullQueueRetainsCommittedInputBeforeAnyBlurAndNeverReplaysIt() =
        withHarness(maxActions = 1, autoAcknowledge = false) { h ->
            val ic = h.connection()
            assertTrue(h.input.commit(h.lease, "already owned"))
            assertTrue(ic.setComposingText("draft", 1))
            // True acknowledges local editor ownership, not transport delivery.
            assertTrue(ic.commitText("final \uD83D\uDE00", 1))
            assertEquals("", h.view.text.toString())
            assertEquals("final \uD83D\uDE00", h.input.retainedDraft)
            assertEquals(listOf(TerminalInputAction.Commit("already owned")), h.actions)
            assertNotNull(h.input.error)
            h.accept()
            assertEquals(1, h.actions.size)
            assertFalse(ic.finishComposingText())
            assertTrue(h.focusSink.requestFocus())
            assertEquals("", h.view.text.toString())
            assertEquals("final \uD83D\uDE00", h.input.retainedDraft)
            h.input.discardRetainedDraft()
            assertTrue(h.view.requestFocus())
            val fresh = h.connection()
            assertTrue(fresh.finishComposingText())
            assertEquals(1, h.actions.size)
            assertTrue(fresh.commitText("explicit fresh input", 1))
            assertEquals(TerminalInputAction.Commit("explicit fresh input"), h.actions.last())
            assertEquals(2, h.actions.size)
        }

    @Test
    fun committedUnsentDraftSurvivesBlurWithoutReplayingIntoAnotherHost() =
        withHarness(maxActions = 1, autoAcknowledge = false) { h ->
            val ic = h.connection()
            assertTrue(h.input.commit(h.lease, "already owned"))
            assertTrue(ic.commitText("keep this exact \u20AC", 1))
            assertEquals("", h.view.text.toString())
            assertEquals("keep this exact \u20AC", h.input.retainedDraft)
            assertTrue(h.focusSink.requestFocus())
            assertEquals("keep this exact \u20AC", h.input.retainedDraft)
            assertEquals("", h.view.text.toString())
            h.accept()
            val nextLease = requireNotNull(h.queue.updateHost(Any(), true))
            h.input.bindLease(nextLease)
            h.view.bind(h.input, nextLease, true)
            assertTrue(h.view.requestFocus())
            assertNull(h.view.onCreateInputConnection(EditorInfo()))
            assertEquals(1, h.actions.size)
            assertEquals("keep this exact \u20AC", h.input.retainedDraft)
            h.input.discardRetainedDraft()
            assertTrue(h.connection().commitText("explicit fresh input", 1))
            assertEquals(TerminalInputAction.Commit("explicit fresh input"), h.actions.last())
            assertEquals(2, h.actions.size)
        }

    @Test
    fun imeEnterDownUpAndEditorActionEachDispatchOnce() = withHarness { h ->
        val ic = h.connection()
        assertTrue(ic.sendKeyEvent(key(KeyEvent.KEYCODE_ENTER)))
        assertTrue(ic.sendKeyEvent(key(KeyEvent.KEYCODE_ENTER, action = KeyEvent.ACTION_UP)))
        assertEquals(listOf(TerminalInputAction.Key("Enter", 13)), h.actions)
        assertTrue(ic.performEditorAction(EditorInfo.IME_ACTION_DONE))
        assertEquals(
            listOf(TerminalInputAction.Key("Enter", 13), TerminalInputAction.Key("Enter", 13)),
            h.actions,
        )
    }

    @Test
    fun backAndMetaShortcutsDoNotBecomeTerminalEscapeOrText() = withHarness { h ->
        val ic = h.connection()
        ic.sendKeyEvent(key(KeyEvent.KEYCODE_BACK))
        ic.sendKeyEvent(key(KeyEvent.KEYCODE_BACK, action = KeyEvent.ACTION_UP))
        ic.sendKeyEvent(UnicodeKey(KeyEvent.KEYCODE_A, 'a'.code, KeyEvent.META_META_ON))
        assertTrue(h.actions.isEmpty())
    }

    @Test
    fun ctrlAltTabReturnsToAppControlsInsteadOfSendingTerminalTab() = withHarness { h ->
        val directions = mutableListOf<Boolean>()
        h.view.onLeaveTerminal = { backwards -> directions += backwards; true }
        val ic = h.connection()
        assertTrue(ic.sendKeyEvent(key(KeyEvent.KEYCODE_TAB, meta = KeyEvent.META_CTRL_ON or KeyEvent.META_ALT_ON)))
        assertTrue(ic.sendKeyEvent(key(KeyEvent.KEYCODE_TAB, action = KeyEvent.ACTION_UP)))
        assertTrue(
            ic.sendKeyEvent(
                key(KeyEvent.KEYCODE_TAB, meta = KeyEvent.META_CTRL_ON or KeyEvent.META_ALT_ON or KeyEvent.META_SHIFT_ON),
            ),
        )
        assertEquals(listOf(false, true), directions)
        assertTrue(h.actions.isEmpty())
    }

    @Test
    fun numpadIdentityAndFunctionKeysRemainAvailableToLiveXtermModeEncoding() = withHarness { h ->
        val ic = h.connection()
        assertTrue(ic.sendKeyEvent(key(KeyEvent.KEYCODE_NUMPAD_1, meta = KeyEvent.META_NUM_LOCK_ON)))
        assertTrue(ic.sendKeyEvent(key(KeyEvent.KEYCODE_NUMPAD_1)))
        assertTrue(ic.sendKeyEvent(key(KeyEvent.KEYCODE_F12)))
        assertEquals(
            listOf(
                TerminalInputAction.Key("Numpad1", 97),
                TerminalInputAction.Key("End", 35),
                TerminalInputAction.Key("F12", 123),
            ),
            h.actions,
        )
    }

    @Test
    fun rightAltPrintableTextRemainsTextWhileLeftAltRemainsTerminalModifier() = withHarness { h ->
        val ic = h.connection()
        assertTrue(
            ic.sendKeyEvent(
                UnicodeKey(KeyEvent.KEYCODE_E, '\u20AC'.code, KeyEvent.META_ALT_ON or KeyEvent.META_ALT_RIGHT_ON),
            ),
        )
        assertTrue(
            ic.sendKeyEvent(
                UnicodeKey(KeyEvent.KEYCODE_E, 'e'.code, KeyEvent.META_ALT_ON or KeyEvent.META_ALT_LEFT_ON),
            ),
        )
        assertEquals(
            listOf(TerminalInputAction.Commit("\u20AC"), TerminalInputAction.Key("e", 69, alt = true)),
            h.actions,
        )
    }

    @Test
    fun invalidSelectionAndCompositionRangesDoNotMutateOrSendTheDraft() = withHarness { h ->
        val ic = h.connection()
        assertTrue(ic.setComposingText("draft", 1))
        assertFalse(ic.setSelection(-1, 1))
        assertFalse(ic.setSelection(0, 100))
        assertFalse(ic.setComposingRegion(-1, 2))
        assertFalse(ic.setComposingRegion(0, 100))
        assertEquals("draft", h.view.text.toString())
        assertTrue(h.actions.isEmpty())
    }

    @Test
    fun oversizedImeReplacementPreservesTheExistingCompositionExactly() = withHarness { h ->
        val ic = h.connection()
        assertTrue(ic.setComposingText("keep", 1))
        val oversized = "\u00E9".repeat(32_753)
        assertFalse(ic.setComposingText(oversized, 1))
        assertEquals("keep", h.view.text.toString())
        assertFalse(ic.commitText(oversized, 1))
        assertEquals("keep", h.view.text.toString())
        assertTrue(h.actions.isEmpty())
        assertTrue(ic.commitText("kept", 1))
        assertEquals(listOf(TerminalInputAction.Commit("kept")), h.actions)
    }

    @Test
    fun api34ReplaceTextCommitsTheFinalEditedTextExactlyOnce() = withHarness { h ->
        val ic = h.connection()
        assertTrue(ic.setComposingText("ni", 1))
        assertTrue(ic.replaceText(0, 2, "\u4F60\uD83D\uDE00", 1, null))
        assertEquals(listOf(TerminalInputAction.Commit("\u4F60\uD83D\uDE00")), h.actions)
        assertEquals("", h.view.text.toString())
        assertTrue(ic.finishComposingText())
        assertEquals(1, h.actions.size)
    }

    @Test
    fun api34ReplaceTextRejectsOversizedAndStaleEditsWithoutChangingTheDraft() = withHarness { h ->
        val old = h.connection()
        assertTrue(old.setComposingText("keep", 1))
        assertFalse(old.replaceText(0, 4, "\u00E9".repeat(32_753), 1, null))
        assertEquals("keep", h.view.text.toString())
        val current = h.connection()
        assertTrue(current.setComposingText("current", 1))
        assertFalse(old.replaceText(0, 7, "stale", 1, null))
        assertEquals("current", h.view.text.toString())
        assertTrue(h.actions.isEmpty())
    }

    @Test
    fun zeroLengthComposingRegionFinishesPreviewOnce() = withHarness { h ->
        val ic = h.connection()
        assertTrue(ic.setComposingText("finished", 1))
        assertTrue(ic.setComposingRegion(0, 0))
        assertEquals(listOf(TerminalInputAction.Commit("finished")), h.actions)
        assertEquals("", h.view.text.toString())
        assertTrue(ic.setComposingRegion(0, 0))
        assertEquals(1, h.actions.size)
    }

    @Test
    fun retainedRecoveryStateCannotAccumulateHiddenHardwareTextForLaterReplay() =
        withHarness(maxActions = 1, autoAcknowledge = false) { h ->
            val ic = h.connection()
            assertTrue(h.input.commit(h.lease, "owned"))
            assertTrue(ic.commitText("retained", 1))
            assertEquals("retained", h.input.retainedDraft)
            h.view.onKeyDown(KeyEvent.KEYCODE_Z, UnicodeKey(KeyEvent.KEYCODE_Z, 'z'.code))
            assertEquals("", h.view.text.toString())
            assertEquals(listOf(TerminalInputAction.Commit("owned")), h.actions)
            h.accept()
            h.input.discardRetainedDraft()
            val fresh = h.connection()
            assertTrue(fresh.sendKeyEvent(UnicodeKey(KeyEvent.KEYCODE_X, 'x'.code)))
            assertEquals(
                listOf(TerminalInputAction.Commit("owned"), TerminalInputAction.Commit("x")),
                h.actions,
            )
        }

    @Test
    fun blurPreservesCompletedFragmentButCancelsOnlyTheComposingSuffix() = withHarness { h ->
        val old = h.connection()
        // Exercise mixed editable state directly; failed commits now transfer immediately.
        h.view.setText("completed prefix ")
        h.view.setSelection(h.view.text.length)
        assertTrue(old.setComposingText("unfinished suffix", 1))
        assertEquals("completed prefix unfinished suffix", h.view.text.toString())
        assertTrue(h.focusSink.requestFocus())
        assertEquals("completed prefix ", h.input.retainedDraft)
        assertEquals("", h.view.text.toString())
        assertFalse(old.finishComposingText())
        assertFalse(old.commitText("late", 1))
        assertTrue(h.actions.isEmpty())
    }

    @Test
    fun retiringOldViewCannotClearReplacementViewsModifierLatch() = withHarness { h ->
        val old = h.connection()
        val nextLease = requireNotNull(h.queue.updateHost(Any(), true))
        h.input.bindLease(nextLease)
        val nextView = NativeTerminalInputView(h.activity)
        h.layout.addView(nextView)
        nextView.bind(h.input, nextLease, true)
        assertTrue(nextView.requestFocus())
        h.input.toggleCtrl()
        assertTrue(h.input.ctrl)
        h.view.bind(h.input, null, false)
        old.closeConnection()
        h.layout.removeView(h.view)
        assertTrue(h.input.ctrl)
        val next = requireNotNull(nextView.onCreateInputConnection(EditorInfo()))
        assertTrue(next.commitText("x", 1))
        assertEquals(listOf(TerminalInputAction.Key("x", 88, ctrl = true)), h.actions)
    }

    @Test
    fun compositionReplacementClearsPreviousDeadAccent() = withHarness { h ->
        val ic = h.connection()
        val acute = KeyCharacterMap.COMBINING_ACCENT or 0x00B4
        assertTrue(ic.sendKeyEvent(UnicodeKey(KeyEvent.KEYCODE_APOSTROPHE, acute)))
        assertTrue(ic.setSelection(0, h.view.text.length))
        assertTrue(ic.setComposingText("", 1))
        assertEquals("", h.view.text.toString())
        assertTrue(ic.sendKeyEvent(UnicodeKey(KeyEvent.KEYCODE_E, 'e'.code)))
        assertEquals(listOf(TerminalInputAction.Commit("e")), h.actions)
    }

    @Test
    fun ctrlNumpadZeroWithoutNumLockCopiesLocalSelectionWithoutTerminalInput() = withHarness { h ->
        val ic = h.connection()
        val clipboard = h.activity.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        clipboard.setPrimaryClip(ClipData.newPlainText("before", "previous clipboard"))
        h.view.setText("local unsent selection")
        h.view.setSelection(0, h.view.text.length)
        assertTrue(
            ic.sendKeyEvent(key(KeyEvent.KEYCODE_NUMPAD_0, meta = KeyEvent.META_CTRL_ON)),
        )
        ic.sendKeyEvent(key(KeyEvent.KEYCODE_NUMPAD_0, action = KeyEvent.ACTION_UP, meta = KeyEvent.META_CTRL_ON))
        assertEquals("local unsent selection", h.view.text.toString())
        assertEquals("local unsent selection", clipboard.primaryClip?.getItemAt(0)?.text?.toString())
        assertTrue(h.actions.isEmpty())
        assertEquals(0, h.queue.state.pending)
        assertNull(h.queue.state.error)
        assertNull(h.input.error)
    }

    @Test
    fun numpadDotWithoutNumLockDeletesLocalComposingCodePointOnly() = withHarness { h ->
        val ic = h.connection()
        assertTrue(ic.setComposingText("\uD83D\uDE00x", 1))
        assertTrue(ic.setSelection(0, 0))
        assertTrue(ic.sendKeyEvent(key(KeyEvent.KEYCODE_NUMPAD_DOT)))
        assertTrue(ic.sendKeyEvent(key(KeyEvent.KEYCODE_NUMPAD_DOT, action = KeyEvent.ACTION_UP)))
        assertEquals("x", h.view.text.toString())
        assertEquals(0, h.view.selectionStart)
        assertEquals(0, h.view.selectionEnd)
        assertTrue(h.actions.isEmpty())
        assertEquals(0, h.queue.state.pending)
        assertNull(h.queue.state.error)
        assertNull(h.input.error)
    }
}
