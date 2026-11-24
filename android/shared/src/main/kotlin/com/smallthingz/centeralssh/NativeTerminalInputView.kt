package com.smallthingz.centeralssh

import android.content.ClipboardManager
import android.content.Context
import android.graphics.Typeface
import android.text.Editable
import android.text.InputType
import android.text.Selection
import android.view.KeyCharacterMap
import android.view.KeyEvent
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputMethodManager
import android.view.inputmethod.TextAttribute
import android.widget.EditText

/**
 * A visible native editor for uncommitted IME text. The remote terminal owns committed text.
 * No TextWatcher sends data: IME commit, explicit paste and hardware key paths are distinct.
 */
internal class NativeTerminalInputView(context: Context) : EditText(context) {
    private var input: TerminalInteractiveInput? = null
    private var lease: TerminalInputLease? = null
    private var admitted = false
    private var connection: TerminalConnection? = null
    private var deadAccent = 0
    private val handledKeys = mutableSetOf<Int>()
    var onTerminalFocusChanged: (Boolean) -> Unit = {}
    var onLocalScroll: (Boolean) -> Boolean = { false }
    var onLeaveTerminal: (Boolean) -> Boolean = { false }
    var isCurrent: () -> Boolean = { true }

    init {
        typeface = Typeface.MONOSPACE
        inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_MULTI_LINE or
            InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
        imeOptions = EditorInfo.IME_ACTION_NONE or EditorInfo.IME_FLAG_NO_EXTRACT_UI or
            EditorInfo.IME_FLAG_NO_FULLSCREEN or EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING
        maxLines = 2
        minLines = 1
        hint = "Terminal input"
        contentDescription = "Terminal input. Composed text is sent when committed. Ctrl Alt Tab moves to app controls."
        setSelectAllOnFocus(false)
        setSingleLine(false)
        setOnFocusChangeListener { _, focused ->
            if (!focused) invalidateConnection(cancelDraft = true)
            onTerminalFocusChanged(focused)
        }
    }

    fun bind(input: TerminalInteractiveInput, lease: TerminalInputLease?, enabled: Boolean) {
        val changed = this.input !== input || this.lease !== lease || admitted != enabled
        if (changed) invalidateConnection(cancelDraft = true)
        this.input = input
        this.lease = lease
        admitted = enabled && lease != null
        isEnabled = admitted
        if (changed && hasFocus() && admitted) {
            (context.getSystemService(Context.INPUT_METHOD_SERVICE) as? InputMethodManager)?.restartInput(this)
        }
    }

    private fun available(): Boolean = admitted && isEnabled && isAttachedToWindow && hasWindowFocus() && hasFocus() && isCurrent() &&
        lease != null && input?.queue?.state?.lease === lease && input?.retainedDraft == null

    private fun invalidateConnection(cancelDraft: Boolean) {
        connection?.invalidate()
        connection = null
        handledKeys.clear()
        if (cancelDraft) {
            val start = BaseInputConnection.getComposingSpanStart(text)
            val end = BaseInputConnection.getComposingSpanEnd(text)
            val hadPreview = deadAccent != 0 || start >= 0 && end > start
            val retained = when {
                deadAccent != 0 -> ""
                start >= 0 && end > start -> text.substring(0, start) + text.substring(end)
                else -> text.toString()
            }
            BaseInputConnection.removeComposingSpans(text)
            text.clear()
            if (input?.queue?.state?.lease === lease) input?.cancelComposition(hadPreview)
            if (retained.isNotEmpty()) input?.retainDraft(retained)
        }
        deadAccent = 0
    }

    /** Retire only this binding; an older composition must not dismiss a successor's IME. */
    fun releaseInput(expectedInput: TerminalInteractiveInput) {
        if (input !== expectedInput) return
        admitted = false
        invalidateConnection(cancelDraft = true)
        input = null
        lease = null
        val token = windowToken
        val manager = context.getSystemService(Context.INPUT_METHOD_SERVICE) as? InputMethodManager
        if (token != null && manager?.isActive(this) == true) {
            manager.hideSoftInputFromWindow(token, 0)
        }
        isEnabled = false
        clearFocus()
    }

    override fun onDetachedFromWindow() {
        input?.let(::releaseInput)
        super.onDetachedFromWindow()
    }

    override fun onWindowFocusChanged(hasWindowFocus: Boolean) {
        if (!hasWindowFocus) invalidateConnection(cancelDraft = true)
        super.onWindowFocusChanged(hasWindowFocus)
    }

    override fun onCreateInputConnection(outAttrs: EditorInfo): InputConnection? {
        if (!available()) return null
        outAttrs.inputType = inputType
        outAttrs.imeOptions = imeOptions
        outAttrs.initialSelStart = selectionStart
        outAttrs.initialSelEnd = selectionEnd
        connection?.invalidate()
        return TerminalConnection(lease!!).also { connection = it }
    }

    private fun flushDraft(): Boolean {
        if (!available()) return false
        if (deadAccent != 0 || BaseInputConnection.getComposingSpanStart(text) >= 0 &&
            BaseInputConnection.getComposingSpanEnd(text) > BaseInputConnection.getComposingSpanStart(text)) {
            input?.report("Finish composing text before sending a terminal key or pasting.")
            return false
        }
        if (text.isEmpty()) return true
        val committed = text.toString()
        val accepted = input!!.commit(lease, committed)
        // A failed candidate may be removed before AndroidView.onRelease. Retained session
        // ownership must be visible synchronously to its recovery snapshot, not only on blur.
        if (!accepted) input!!.retainDraft(committed)
        BaseInputConnection.removeComposingSpans(text)
        text.clear()
        deadAccent = 0
        return accepted
    }

    fun sendKey(key: TerminalInputAction.Key): Boolean {
        if (!available()) return false
        val start = BaseInputConnection.getComposingSpanStart(text)
        val end = BaseInputConnection.getComposingSpanEnd(text)
        if (key.key == "Escape" && (deadAccent != 0 || start >= 0 && end > start)) {
            if (deadAccent != 0) text.clear() else text.delete(start, end)
            BaseInputConnection.removeComposingSpans(text)
            deadAccent = 0
        }
        if (!flushDraft()) return false
        return input!!.key(lease, key)
    }

    /** This is explicit paste only; normal multi-character IME commits are never paste actions. */
    fun paste(value: String): Boolean {
        if (!available() || !flushDraft()) return false
        return input!!.paste(lease, value)
    }

    private fun pasteClipboard(): Boolean {
        if (!available()) return false
        val clipboard = context.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager ?: return false
        val clip = clipboard.primaryClip ?: return false
        if (clip.itemCount == 0) return false
        val value = clip.getItemAt(0).coerceToText(context)?.toString() ?: return false
        return paste(value)
    }

    override fun onTextContextMenuItem(id: Int): Boolean = when (id) {
        android.R.id.paste, android.R.id.pasteAsPlainText -> pasteClipboard()
        android.R.id.cut -> super.onTextContextMenuItem(id).also { if (it) deadAccent = 0 }
        else -> super.onTextContextMenuItem(id)
    }

    private fun replaceLocal(value: CharSequence): Boolean {
        if (!canReplace(value)) return false
        val start = selectionStart.coerceAtLeast(0).coerceAtMost(text.length)
        val end = selectionEnd.coerceAtLeast(0).coerceAtMost(text.length)
        text.replace(minOf(start, end), maxOf(start, end), value)
        Selection.setSelection(text, minOf(start, end) + value.length)
        return true
    }

    private fun canReplace(value: CharSequence?): Boolean {
        val composingStart = BaseInputConnection.getComposingSpanStart(text)
        val composingEnd = BaseInputConnection.getComposingSpanEnd(text)
        val from = if (composingStart >= 0 && composingEnd >= 0) minOf(composingStart, composingEnd)
            else minOf(selectionStart, selectionEnd).coerceIn(0, text.length)
        val to = if (composingStart >= 0 && composingEnd >= 0) maxOf(composingStart, composingEnd)
            else maxOf(selectionStart, selectionEnd).coerceIn(0, text.length)
        return canReplaceRange(value, from, to)
    }

    private fun canReplaceRange(value: CharSequence?, from: Int, to: Int): Boolean {
        val proposed = text.substring(0, from) + (value ?: "") + text.substring(to)
        if (proposed.toByteArray(Charsets.UTF_8).size <= 65_504) return true
        input?.report("This input is too large. Send smaller portions of text.")
        return false
    }

    private fun deleteLocal(backwards: Boolean): Boolean {
        if (text.isEmpty()) return false
        val start = selectionStart.coerceIn(0, text.length)
        val end = selectionEnd.coerceIn(0, text.length)
        if (start != end) {
            text.delete(minOf(start, end), maxOf(start, end))
            Selection.setSelection(text, minOf(start, end))
        } else if (backwards && start > 0) {
            val from = Character.offsetByCodePoints(text, start, -1)
            text.delete(from, start)
            Selection.setSelection(text, from)
        } else if (!backwards && end < text.length) {
            text.delete(end, Character.offsetByCodePoints(text, end, 1))
            Selection.setSelection(text, end)
        }
        deadAccent = 0
        return true
    }

    override fun onKeyDown(keyCode: Int, event: KeyEvent): Boolean {
        if (event.isMetaPressed || keyCode == KeyEvent.KEYCODE_BACK) {
            return super.onKeyDown(keyCode, event)
        }
        if (!available()) return false // Never let EditText collect hidden input behind a retired lease.
        if (KeyEvent.isModifierKey(keyCode)) return super.onKeyDown(keyCode, event)
        if (keyCode == KeyEvent.KEYCODE_TAB && event.isCtrlPressed && event.isAltPressed) {
            return onLeaveTerminal(event.isShiftPressed).also { if (it) handledKeys += keyCode }
        }
        val keypad = keypadKey(keyCode, event)
        val named = keypad ?: namedKey(keyCode)
        // Resolve keypad navigation before local shortcuts; Ctrl+NumLock-off Numpad0 is Copy.
        if (named?.first == "Insert" && event.isShiftPressed ||
            keyCode == KeyEvent.KEYCODE_V && event.isCtrlPressed && event.isShiftPressed) {
            val accepted = pasteClipboard()
            handledKeys += keyCode
            return accepted || input?.error != null
        }
        if (named?.first == "Insert" && event.isCtrlPressed) {
            // This editor owns only local uncommitted selection. Remote output has its own selection UI.
            return onTextContextMenuItem(android.R.id.copy)
        }
        if (event.isShiftPressed && !event.isCtrlPressed && !event.isAltPressed &&
            (named?.first == "PageUp" || named?.first == "PageDown")) {
            return onLocalScroll(named?.first == "PageUp").also { if (it) handledKeys += keyCode }
        }
        if (named?.first == "Backspace" && deleteLocal(backwards = true) ||
            named?.first == "Delete" && deleteLocal(backwards = false)) {
            handledKeys += keyCode
            return true
        }
        if (named != null) {
            val accepted = sendKey(TerminalInputAction.Key(named.first, named.second,
                shift = event.isShiftPressed, ctrl = event.isCtrlPressed, alt = event.isAltPressed,
                repeat = event.repeatCount > 0))
            handledKeys += keyCode
            return accepted || input?.error != null
        }
        val withoutCommandModifiers = event.metaState and
            (KeyEvent.META_CTRL_MASK or KeyEvent.META_ALT_MASK or KeyEvent.META_META_MASK).inv()
        val unicode = event.getUnicodeChar(if (event.isCtrlPressed ||
            event.isAltPressed && event.metaState and KeyEvent.META_ALT_RIGHT_ON == 0)
            withoutCommandModifiers else event.metaState)
        if (unicode and KeyCharacterMap.COMBINING_ACCENT != 0) {
            if (!flushDraft()) return true
            deadAccent = unicode and KeyCharacterMap.COMBINING_ACCENT_MASK
            if (!replaceLocal(String(Character.toChars(deadAccent)))) deadAccent = 0
            handledKeys += keyCode
            return true
        }
        val altGraph = event.metaState and KeyEvent.META_ALT_RIGHT_ON != 0 &&
            event.metaState and KeyEvent.META_ALT_LEFT_ON == 0 && !event.isCtrlPressed && unicode > 0
        if (event.isCtrlPressed || event.isAltPressed && !altGraph) {
            val code = domKeyCode(keyCode) ?: return super.onKeyDown(keyCode, event)
            val key = if (unicode > 0 && Character.isValidCodePoint(unicode)) {
                String(Character.toChars(unicode))
            } else if (keyCode == KeyEvent.KEYCODE_SPACE) " " else ""
            if (key.isEmpty()) return super.onKeyDown(keyCode, event)
            val accepted = sendKey(TerminalInputAction.Key(key, code, event.isShiftPressed,
                ctrl = event.isCtrlPressed, alt = event.isAltPressed, repeat = event.repeatCount > 0))
            handledKeys += keyCode
            return accepted || input?.error != null
        }
        if (unicode > 0 && Character.isValidCodePoint(unicode)) {
            val committed = if (deadAccent != 0) {
                val accent = deadAccent
                val combined = KeyCharacterMap.getDeadChar(accent, unicode)
                text.clear()
                deadAccent = 0
                if (combined != 0) String(Character.toChars(combined))
                else String(Character.toChars(accent)) + String(Character.toChars(unicode))
            } else {
                if (!flushDraft()) return true
                String(Character.toChars(unicode))
            }
            replaceLocal(committed)
            flushDraft()
            handledKeys += keyCode
            return true
        }
        return super.onKeyDown(keyCode, event)
    }

    override fun onKeyUp(keyCode: Int, event: KeyEvent): Boolean =
        if (handledKeys.remove(keyCode)) true else super.onKeyUp(keyCode, event)

    override fun onKeyMultiple(keyCode: Int, repeatCount: Int, event: KeyEvent): Boolean {
        if (!available()) return false
        val chars = event.characters
        if (available() && keyCode == KeyEvent.KEYCODE_UNKNOWN && !chars.isNullOrEmpty()) {
            if (!flushDraft()) return true
            replaceLocal(chars)
            flushDraft()
            return true
        }
        return super.onKeyMultiple(keyCode, repeatCount, event)
    }

    private inner class TerminalConnection(private val expected: TerminalInputLease) : BaseInputConnection(this@NativeTerminalInputView, true) {
        private var active = true
        fun invalidate() { active = false }
        private fun valid() = active && connection === this && lease === expected && available()
        override fun getEditable(): Editable? = if (valid()) this@NativeTerminalInputView.text else null

        override fun setComposingText(value: CharSequence?, newCursorPosition: Int): Boolean {
            if (!valid() || !canReplace(value)) return false
            deadAccent = 0
            return super.setComposingText(value, newCursorPosition)
        }
        override fun setComposingRegion(start: Int, end: Int): Boolean {
            if (!valid() || start < 0 || end < 0 || start > text.length || end > text.length) return false
            deadAccent = 0
            if (!super.setComposingRegion(start, end)) return false
            if (start == end) flushDraft()
            return true
        }
        override fun setSelection(start: Int, end: Int): Boolean =
            valid() && start >= 0 && end >= 0 && start <= text.length && end <= text.length &&
                super.setSelection(start, end)
        override fun commitText(value: CharSequence?, newCursorPosition: Int): Boolean {
            if (!valid() || !canReplace(value)) return false
            if (!super.commitText(value, newCursorPosition)) return false
            deadAccent = 0
            flushDraft()
            return true // The editor owns unsent text even if the downstream queue is temporarily full.
        }
        @android.annotation.TargetApi(34)
        override fun replaceText(start: Int, end: Int, value: CharSequence, newCursorPosition: Int,
            textAttribute: TextAttribute?): Boolean {
            if (!valid() || start < 0 || end < 0) return false
            val from = minOf(start, end).coerceAtMost(text.length)
            val to = maxOf(start, end).coerceAtMost(text.length)
            if (!canReplaceRange(value, from, to)) return false
            if (!super.replaceText(start, end, value, newCursorPosition, textAttribute)) return false
            deadAccent = 0
            flushDraft()
            return true
        }
        override fun finishComposingText(): Boolean {
            if (!valid()) return false
            super.finishComposingText()
            deadAccent = 0
            flushDraft()
            return true // Finishing local composition is not an assertion of remote delivery.
        }
        override fun closeConnection() {
            // BaseInputConnection.closeConnection invokes finishComposingText. Never submit during teardown.
            if (!active) return
            invalidate()
            if (connection === this) invalidateConnection(cancelDraft = true)
            super.closeConnection()
        }
        override fun deleteSurroundingText(beforeLength: Int, afterLength: Int): Boolean {
            if (!valid() || beforeLength < 0 || afterLength < 0) return false
            if (text.isNotEmpty()) {
                deadAccent = 0
                return super.deleteSurroundingText(beforeLength, afterLength)
            }
            return deleteRemote(beforeLength, afterLength)
        }
        override fun deleteSurroundingTextInCodePoints(beforeLength: Int, afterLength: Int): Boolean {
            if (!valid() || beforeLength < 0 || afterLength < 0) return false
            if (text.isNotEmpty()) {
                deadAccent = 0
                return super.deleteSurroundingTextInCodePoints(beforeLength, afterLength)
            }
            return deleteRemote(beforeLength, afterLength)
        }
        private fun deleteRemote(before: Int, after: Int): Boolean {
            if (before > 32 || after > 32 || before + after > 32) {
                input?.report("The keyboard requested too many deletions at once.")
                return false
            }
            return input!!.delete(expected, before, after)
        }
        override fun sendKeyEvent(event: KeyEvent): Boolean {
            if (!valid()) return false
            return when (event.action) {
                KeyEvent.ACTION_DOWN -> onKeyDown(event.keyCode, event)
                KeyEvent.ACTION_UP -> onKeyUp(event.keyCode, event)
                KeyEvent.ACTION_MULTIPLE -> onKeyMultiple(event.keyCode, event.repeatCount, event)
                else -> false
            }
        }
        override fun performEditorAction(editorAction: Int): Boolean =
            valid() && sendKey(TerminalInputAction.Key("Enter", 13))
        override fun performContextMenuAction(id: Int): Boolean = valid() && onTextContextMenuItem(id)
        override fun getTextBeforeCursor(length: Int, flags: Int): CharSequence? =
            if (valid() && length >= 0) super.getTextBeforeCursor(length, flags) else null
        override fun getTextAfterCursor(length: Int, flags: Int): CharSequence? =
            if (valid() && length >= 0) super.getTextAfterCursor(length, flags) else null
        override fun getSelectedText(flags: Int): CharSequence? = if (valid()) super.getSelectedText(flags) else null
    }

    private fun namedKey(code: Int): Pair<String, Int>? = when (code) {
        KeyEvent.KEYCODE_DEL -> "Backspace" to 8
        KeyEvent.KEYCODE_TAB -> "Tab" to 9
        KeyEvent.KEYCODE_ENTER -> "Enter" to 13
        KeyEvent.KEYCODE_ESCAPE -> "Escape" to 27
        KeyEvent.KEYCODE_DPAD_LEFT -> "ArrowLeft" to 37
        KeyEvent.KEYCODE_DPAD_UP -> "ArrowUp" to 38
        KeyEvent.KEYCODE_DPAD_RIGHT -> "ArrowRight" to 39
        KeyEvent.KEYCODE_DPAD_DOWN -> "ArrowDown" to 40
        KeyEvent.KEYCODE_MOVE_HOME -> "Home" to 36
        KeyEvent.KEYCODE_MOVE_END -> "End" to 35
        KeyEvent.KEYCODE_PAGE_UP -> "PageUp" to 33
        KeyEvent.KEYCODE_PAGE_DOWN -> "PageDown" to 34
        KeyEvent.KEYCODE_INSERT -> "Insert" to 45
        KeyEvent.KEYCODE_FORWARD_DEL -> "Delete" to 46
        in KeyEvent.KEYCODE_F1..KeyEvent.KEYCODE_F12 -> "F" + (code - KeyEvent.KEYCODE_F1 + 1) to (112 + code - KeyEvent.KEYCODE_F1)
        else -> null
    }

    private fun keypadKey(code: Int, event: KeyEvent): Pair<String, Int>? {
        if (code in KeyEvent.KEYCODE_NUMPAD_0..KeyEvent.KEYCODE_NUMPAD_9) {
            val digit = code - KeyEvent.KEYCODE_NUMPAD_0
            if (!event.isNumLockOn && !event.isShiftPressed) return when (digit) {
                0 -> "Insert" to 45
                1 -> "End" to 35
                2 -> "ArrowDown" to 40
                3 -> "PageDown" to 34
                4 -> "ArrowLeft" to 37
                6 -> "ArrowRight" to 39
                7 -> "Home" to 36
                8 -> "ArrowUp" to 38
                9 -> "PageUp" to 33
                else -> "Clear" to 12
            }
            return "Numpad$digit" to (96 + digit)
        }
        return when (code) {
            KeyEvent.KEYCODE_NUMPAD_ENTER -> "NumpadEnter" to 13
            KeyEvent.KEYCODE_NUMPAD_ADD -> "NumpadAdd" to 107
            KeyEvent.KEYCODE_NUMPAD_SUBTRACT -> "NumpadSubtract" to 109
            KeyEvent.KEYCODE_NUMPAD_MULTIPLY -> "NumpadMultiply" to 106
            KeyEvent.KEYCODE_NUMPAD_DIVIDE -> "NumpadDivide" to 111
            KeyEvent.KEYCODE_NUMPAD_DOT -> if (!event.isNumLockOn && !event.isShiftPressed) "Delete" to 46 else "NumpadDecimal" to 110
            KeyEvent.KEYCODE_NUMPAD_COMMA -> "NumpadComma" to 108
            KeyEvent.KEYCODE_NUMPAD_EQUALS -> "NumpadEqual" to 187
            else -> null
        }
    }

    private fun domKeyCode(code: Int): Int? = when (code) {
        in KeyEvent.KEYCODE_A..KeyEvent.KEYCODE_Z -> 65 + code - KeyEvent.KEYCODE_A
        in KeyEvent.KEYCODE_0..KeyEvent.KEYCODE_9 -> 48 + code - KeyEvent.KEYCODE_0
        KeyEvent.KEYCODE_SPACE -> 32
        KeyEvent.KEYCODE_COMMA -> 188
        KeyEvent.KEYCODE_PERIOD -> 190
        KeyEvent.KEYCODE_GRAVE -> 192
        KeyEvent.KEYCODE_MINUS -> 189
        KeyEvent.KEYCODE_EQUALS -> 187
        KeyEvent.KEYCODE_LEFT_BRACKET -> 219
        KeyEvent.KEYCODE_RIGHT_BRACKET -> 221
        KeyEvent.KEYCODE_BACKSLASH -> 220
        KeyEvent.KEYCODE_SEMICOLON -> 186
        KeyEvent.KEYCODE_APOSTROPHE -> 222
        KeyEvent.KEYCODE_SLASH -> 191
        else -> null
    }
}
