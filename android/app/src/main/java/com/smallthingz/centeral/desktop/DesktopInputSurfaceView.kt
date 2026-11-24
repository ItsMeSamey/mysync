package com.smallthingz.centeral.desktop

import android.content.Context
import android.graphics.Rect
import android.os.Handler
import android.os.Looper
import android.text.Editable
import android.text.Selection
import android.text.SpannableStringBuilder
import android.text.InputType
import android.view.KeyEvent
import android.view.SurfaceView
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputMethodManager
import android.view.inputmethod.TextAttribute
import androidx.annotation.RequiresApi

/**
 * Surface ownership stays with the viewer. The editor holds only local uncommitted
 * composition, never a guessed copy of the remote application's document.
 */
internal open class DesktopInputSurfaceView(
    context: Context,
    input: DesktopRemoteInput? = null,
) : SurfaceView(context) {
    private var remoteInput: DesktopRemoteInput? = null
    private var pauseSubscription: AutoCloseable? = null
    private var connection: DesktopTextInputConnection? = null
    private var connectionEpoch = 0L

    init {
        isFocusable = true
        isFocusableInTouchMode = true
        bindInput(input)
    }

    fun bindInput(next: DesktopRemoteInput?) {
        if (remoteInput === next) return
        remoteInput?.pause("Desktop input owner changed")
        pauseSubscription?.close()
        invalidateConnection()
        remoteInput = next
        pauseSubscription = next?.observePaused { invalidateConnection() }
    }

    override fun onCheckIsTextEditor(): Boolean = remoteInput?.canCommitText == true

    override fun onCreateInputConnection(outAttrs: EditorInfo): InputConnection? {
        val input = remoteInput?.takeIf { it.canCommitText } ?: return null
        connection?.discard()
        connectionEpoch++
        val epoch = connectionEpoch
        outAttrs.inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
        outAttrs.imeOptions = EditorInfo.IME_ACTION_NONE or EditorInfo.IME_FLAG_NO_EXTRACT_UI or
            EditorInfo.IME_FLAG_NO_FULLSCREEN or EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING
        outAttrs.initialSelStart = 0
        outAttrs.initialSelEnd = 0
        return DesktopTextInputConnection(this, input) {
            remoteInput === input && connectionEpoch == epoch && input.canCommitText && hasFocus() && hasWindowFocus()
        }.also { connection = it }
    }

    /** Invoke only from the visible Keyboard action after explicit control resume. */
    fun showKeyboard(): Boolean {
        val input = remoteInput ?: return false
        if (!input.canCommitText || !isAttachedToWindow || !isShown) return false
        if (!hasFocus() && !requestFocus()) return false
        val manager = context.getSystemService(InputMethodManager::class.java) ?: return false
        manager.restartInput(this)
        return manager.showSoftInput(this, InputMethodManager.SHOW_IMPLICIT)
    }

    fun hideKeyboard() {
        invalidateConnection()
    }

    internal fun routeComposingKey(event: KeyEvent): Boolean? =
        connection?.takeIf { it.hasPendingComposition() }?.sendKeyEvent(event)

    internal fun finishPendingComposition(): Boolean {
        val pending = connection?.takeIf { it.hasPendingComposition() } ?: return true
        if (pending.finishComposingText()) return true
        remoteInput?.pause("Control paused because pending text could not be sent")
        return false
    }

    override fun onWindowFocusChanged(hasWindowFocus: Boolean) {
        super.onWindowFocusChanged(hasWindowFocus)
        if (!hasWindowFocus) remoteInput?.pause("Control paused when the window lost focus")
    }

    override fun onFocusChanged(gainFocus: Boolean, direction: Int, previouslyFocusedRect: Rect?) {
        super.onFocusChanged(gainFocus, direction, previouslyFocusedRect)
        if (!gainFocus) remoteInput?.pause("Control paused when focus moved")
    }

    override fun onDetachedFromWindow() {
        remoteInput?.pause("Control paused when desktop view detached")
        invalidateConnection()
        super.onDetachedFromWindow()
    }

    private fun invalidateConnection() {
        connectionEpoch++
        connection?.discard()
        connection = null
        context.getSystemService(InputMethodManager::class.java)?.hideSoftInputFromWindow(windowToken, 0)
    }
}

internal class DesktopTextInputConnection(
    private val view: SurfaceView,
    private val input: DesktopRemoteInput,
    private val ownsConnection: () -> Boolean,
) : BaseInputConnection(view, true) {
    private val buffer = SpannableStringBuilder()
    private var closed = false
    private var batchDepth = 0
    private var superclassEditDepth = 0
    private var pauseSubscription: AutoCloseable? = null

    init {
        Selection.setSelection(buffer, 0)
        val subscription = input.observePaused { discard() }
        if (closed) subscription.close() else pauseSubscription = subscription
    }

    override fun getHandler(): Handler = view.handler ?: Handler(Looper.getMainLooper())

    override fun getEditable(): Editable = buffer

    private fun current(): Boolean = !closed && input.canCommitText && ownsConnection()

    fun hasPendingComposition(): Boolean = current() && buffer.isNotEmpty()

    override fun beginBatchEdit(): Boolean {
        if (!current() || batchDepth >= 16 + superclassEditDepth) return false
        batchDepth++
        return true
    }

    override fun endBatchEdit(): Boolean {
        if (!current() || batchDepth == 0) return false
        batchDepth--
        updateSelection()
        return batchDepth != 0
    }

    override fun setComposingText(text: CharSequence?, newCursorPosition: Int): Boolean {
        if (!current() || text == null || text.length > 2048 || newCursorPosition != 1) return false
        if (desktopTextEvents(text.toString()) == null) return false
        buffer.clear()
        Selection.setSelection(buffer, 0)
        val result = superclassEdit { super.setComposingText(text.toString(), newCursorPosition) }
        updateSelection()
        return result
    }

    override fun commitText(text: CharSequence?, newCursorPosition: Int): Boolean {
        if (!current() || text == null || text.length > 2048 ||
            (newCursorPosition != 1 && text.isNotEmpty())
        ) return false
        if (!input.commitText(text.toString())) return false
        clearComposition()
        updateSelection()
        return true
    }

    override fun finishComposingText(): Boolean {
        if (!current()) return false
        if (buffer.isNotEmpty() && !input.commitText(buffer.toString())) return false
        clearComposition()
        updateSelection()
        return true
    }

    override fun setSelection(start: Int, end: Int): Boolean {
        if (!current() || !validBoundary(start) || !validBoundary(end)) return false
        Selection.setSelection(buffer, start, end)
        updateSelection()
        return true
    }

    override fun setComposingRegion(start: Int, end: Int): Boolean {
        if (!current() || minOf(start, end) != 0 || maxOf(start, end) != buffer.length) return false
        val result = superclassEdit { super.setComposingRegion(start, end) }
        updateSelection()
        return result
    }

    override fun deleteSurroundingText(beforeLength: Int, afterLength: Int): Boolean =
        delete(beforeLength, afterLength, codePoints = false)

    override fun deleteSurroundingTextInCodePoints(beforeLength: Int, afterLength: Int): Boolean =
        delete(beforeLength, afterLength, codePoints = true)

    private fun delete(before: Int, after: Int, codePoints: Boolean): Boolean {
        if (!current() || before !in 0..16 || after !in 0..16 || before + after > 16) return false
        if (buffer.isNotEmpty()) {
            val first = Selection.getSelectionStart(buffer)
            val last = Selection.getSelectionEnd(buffer)
            if (!validBoundary(first) || !validBoundary(last)) return false
            val left = minOf(first, last)
            val right = maxOf(first, last)
            val start = if (codePoints) Character.offsetByCodePoints(
                buffer, left, -minOf(before, Character.codePointCount(buffer, 0, left)),
            ) else (left - before).coerceAtLeast(0)
            val end = if (codePoints) Character.offsetByCodePoints(
                buffer, right, minOf(after, Character.codePointCount(buffer, right, buffer.length)),
            ) else (right + after).coerceAtMost(buffer.length)
            if (!validBoundary(start) || !validBoundary(end)) return false
            // BaseInputConnection excludes composing spans from deletion. This
            // buffer contains only our local draft, so edit around its selection.
            buffer.delete(right, end)
            buffer.delete(start, left)
            val removedBefore = left - start
            Selection.setSelection(buffer, first - removedBefore, last - removedBefore)
            updateSelection()
            return true
        }
        // With no local composition, ordinary Backspace/Delete is the only known
        // remote editor operation. No remote selection or text range is inferred.
        return input.deleteAtCursor(before, after)
    }

    override fun sendKeyEvent(event: KeyEvent): Boolean {
        if (!current()) return false
        if (event.isCanceled) {
            input.pause("Control paused after a canceled IME key")
            discard()
            return true
        }
        if (androidKeyToEvdev(event.keyCode) == null) return false
        if (event.keyCode == KeyEvent.KEYCODE_DEL && buffer.isNotEmpty()) {
            return event.action == KeyEvent.ACTION_UP ||
                (event.action == KeyEvent.ACTION_DOWN && deleteComposingBackspace())
        }
        if (event.action == KeyEvent.ACTION_DOWN && buffer.isNotEmpty() && !finishComposingText()) return false
        return when (event.action) {
            KeyEvent.ACTION_DOWN -> input.key(event.keyCode, true, event.repeatCount, event.isCanceled)
            KeyEvent.ACTION_UP -> input.key(event.keyCode, false, event.repeatCount, event.isCanceled)
            else -> false
        }
    }

    override fun performEditorAction(actionCode: Int): Boolean {
        val key = when (actionCode) {
            EditorInfo.IME_ACTION_NEXT -> KeyEvent.KEYCODE_TAB
            EditorInfo.IME_ACTION_DONE, EditorInfo.IME_ACTION_GO, EditorInfo.IME_ACTION_SEARCH,
            EditorInfo.IME_ACTION_SEND -> KeyEvent.KEYCODE_ENTER
            else -> return false
        }
        if (!current() || !finishComposingText()) return false
        return input.tapKey(key)
    }

    @RequiresApi(34)
    override fun replaceText(start: Int, end: Int, text: CharSequence, newCursorPosition: Int,
        textAttribute: TextAttribute?): Boolean = false

    private fun deleteComposingBackspace(): Boolean {
        val first = Selection.getSelectionStart(buffer)
        val last = Selection.getSelectionEnd(buffer)
        if (first !in 0..buffer.length || last !in 0..buffer.length) return false
        var start = minOf(first, last)
        val end = maxOf(first, last)
        if (start == end && start > 0) start = Character.offsetByCodePoints(buffer, start, -1)
        buffer.delete(start, end)
        Selection.setSelection(buffer, start)
        updateSelection()
        return true
    }

    private fun validBoundary(index: Int): Boolean = index in 0..buffer.length &&
        !(index > 0 && index < buffer.length && Character.isHighSurrogate(buffer[index - 1]) &&
            Character.isLowSurrogate(buffer[index]))

    private inline fun <T> superclassEdit(action: () -> T): T {
        superclassEditDepth++
        return try { action() } finally { superclassEditDepth-- }
    }

    /** Close/dispose never turns abandoned composition into a late remote commit. */
    fun discard() {
        if (closed) return
        closed = true
        batchDepth = 0
        pauseSubscription?.close()
        pauseSubscription = null
        clearComposition()
    }

    override fun closeConnection() {
        discard()
        super.closeConnection()
    }

    private fun clearComposition() {
        removeComposingSpans(buffer)
        buffer.clear()
        Selection.setSelection(buffer, 0)
    }

    private fun updateSelection() {
        if (!current() || batchDepth != 0) return
        view.context.getSystemService(InputMethodManager::class.java)?.updateSelection(
            view, Selection.getSelectionStart(buffer), Selection.getSelectionEnd(buffer),
            getComposingSpanStart(buffer), getComposingSpanEnd(buffer),
        )
    }
}
