package com.smallthingz.centeralsync

import android.graphics.Rect
import android.os.Bundle
import android.text.InputType
import android.text.TextWatcher
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.View
import android.view.inputmethod.EditorInfo
import android.widget.FrameLayout
import android.widget.ScrollView
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.widget.doAfterTextChanged
import com.smallthingz.centeralsync.ui.theme.SyncTheme
import smallthingz.ui.components.NativeTextField

internal sealed interface SyncDialogRoute {
    data class Add(val account: String) : SyncDialogRoute
    data class Setup(val item: AvailableSet, val provider: String?, val generation: Long) : SyncDialogRoute
    data class Mode(val setId: String, val account: String?, val original: SyncMode) : SyncDialogRoute
    data class Sharing(val setId: String, val account: String?) : SyncDialogRoute
}

internal class SyncDrafts(saved: Bundle?) {
    private fun mode(value: String?) = SyncMode.entries.firstOrNull { it.wireName == value } ?: SyncMode.SendReceive
    private val legacyAccount = saved?.getString("new_space_name_editing_account")
        ?.takeIf { !saved.containsKey("name") && saved.containsKey("new_space_name_editing_text") }
    var route: SyncDialogRoute? = when (saved?.getString("route")) {
        "add" -> saved.getString("account")?.let { SyncDialogRoute.Add(it) }
        "setup" -> saved.getString("id")?.let { id ->
            SyncDialogRoute.Setup(AvailableSet(id, saved.getString("folderName").orEmpty(), saved.getString("account"),
                saved.getBoolean("write").takeIf { saved.containsKey("write") }), saved.getString("provider"), saved.getLong("generation"))
        }
        "mode" -> saved.getString("id")?.let { SyncDialogRoute.Mode(it, saved.getString("account"), mode(saved.getString("original"))) }
        "sharing" -> saved.getString("id")?.let { SyncDialogRoute.Sharing(it, saved.getString("account")) }
        else -> legacyAccount?.let { SyncDialogRoute.Add(it) }
    }
    var name = (saved?.getString("name") ?: saved?.getString("new_space_name_editing_text")).orEmpty()
    var start = saved?.getInt("start", saved.getInt("new_space_name_editing_selection_start"))?.coerceIn(0, name.length) ?: 0
    var end = saved?.getInt("end", saved.getInt("new_space_name_editing_selection_end"))?.coerceIn(0, name.length) ?: 0
    var editingAccount = saved?.getString("new_space_name_editing_account")
    var selectedMode = mode(saved?.getString("mode"))
    val groups = saved?.getStringArrayList("groups").orEmpty().toMutableSet()
    val optionModes = saved?.getBundle("options")?.let { Bundle(it) } ?: Bundle()
    var handledToken = saved?.getString("handled-picker")
    var nameLockedForPicker = route is SyncDialogRoute.Add && saved?.getBoolean("name-picker-lock") == true
    var setupDetails = saved?.getBoolean("setupDetails") == true

    fun beginAdd(account: String) {
        route = SyncDialogRoute.Add(account)
        name = ""
        start = 0
        end = 0
        selectedMode = SyncMode.SendReceive
        editingAccount = null
        nameLockedForPicker = false
        groups.clear()
    }

    fun save() = Bundle().apply {
        when (val current = route) {
            is SyncDialogRoute.Add -> { putString("route", "add"); putString("account", current.account) }
            is SyncDialogRoute.Setup -> {
                putString("route", "setup")
                putString("id", current.item.id)
                putString("folderName", current.item.name)
                putString("account", current.item.accountId)
                current.item.canWrite?.let { putBoolean("write", it) }
                putString("provider", current.provider)
                putLong("generation", current.generation)
            }
            is SyncDialogRoute.Mode -> {
                putString("route", "mode")
                putString("id", current.setId)
                putString("account", current.account)
                putString("original", current.original.wireName)
            }
            is SyncDialogRoute.Sharing -> {
                putString("route", "sharing")
                putString("id", current.setId)
                putString("account", current.account)
            }
            null -> Unit
        }
        putString("name", name)
        putInt("start", start)
        putInt("end", end)
        putString("new_space_name_editing_account", editingAccount)
        putString("mode", selectedMode.wireName)
        putStringArrayList("groups", ArrayList(groups))
        putBundle("options", Bundle(optionModes))
        putString("handled-picker", handledToken)
        putBoolean("name-picker-lock", nameLockedForPicker)
        putBoolean("setupDetails", setupDetails)
    }
}

internal class SyncNameField(private val theme: SyncTheme, private val draft: SyncDrafts, private val onInput: () -> Unit, changed: () -> Unit) :
    FrameLayout(theme.context), AutoCloseable {
    private val recipe = theme.appearance.joinedFields
    private val field = recipe.createField(context, theme.colors, "Name (optional)",
        object : NativeTextField(context, theme.colors.settingsControls,
            recipe.fieldStyle.editorStyle.copy(outlined = false)) {
            override fun requestRectangleOnScreen(rectangle: Rect, immediate: Boolean): Boolean =
                super.requestRectangleOnScreen(fittingNameReveal(this, rectangle) ?: rectangle, immediate)
        })
    val editor = field.editor
    private val account = (draft.route as SyncDialogRoute.Add).account

    private val group = recipe.createGroup(context, theme.colors, field)
    private var colors = theme.colors
    private var nameWatcher: TextWatcher? = null
    val hasPendingEditingRestore get() = nameWatcher != null && draft.editingAccount == account
    var onEditingRestoreChanged: (() -> Unit)? = null

    private fun recordInput() {
        onInput()
        onEditingRestoreChanged?.invoke()
    }

    private fun cancelEditingRestore() {
        draft.editingAccount = null
        onEditingRestoreChanged?.invoke()
    }

    init {
        addView(group.view)
        editor.inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_CAP_SENTENCES
        editor.setSingleLine(true)
        editor.imeOptions = EditorInfo.IME_ACTION_DONE
        editor.setText(draft.name)
        editor.setSelection(draft.start, draft.end)
        editor.accessibilityDelegate = object : View.AccessibilityDelegate() {
            override fun performAccessibilityAction(host: View, action: Int, args: Bundle?): Boolean {
                val accepted = super.performAccessibilityAction(host, action, args)
                if (accepted && nameWatcher != null) recordInput()
                return accepted
            }
        }
        nameWatcher = editor.doAfterTextChanged { value ->
            draft.name = value.toString()
            recordInput()
            changed()
        }
    }

    private fun fittingNameReveal(requestor: View, rectangle: Rect): Rect? {
        val viewport = generateSequence(parent) { it.parent }.filterIsInstance<ScrollView>().firstOrNull()
            ?: return null
        if (!requestor.isFocused || !requestor.hasWindowFocus() || !requestor.isLaidOut || requestor.isLayoutRequested ||
            !isLaidOut || isLayoutRequested || !viewport.isLaidOut || viewport.isLayoutRequested) return null

        val visible = Rect()
        val location = IntArray(2)
        viewport.getLocationInWindow(location)
        if (!viewport.getGlobalVisibleRect(visible) || !visible.intersect(
                location[0] + viewport.paddingLeft, location[1] + viewport.paddingTop,
                location[0] + viewport.width - viewport.paddingRight,
                location[1] + viewport.height - viewport.paddingBottom)) return null

        // Caret bounds omit the floating label above the editor. Include the named
        // field only when it fits, and retain the caller's complete original request.
        val reveal = Rect(0, 0, width, height)
        offsetRectIntoDescendantCoords(requestor, reveal)
        reveal.union(rectangle)
        if (width <= 0 || height <= 0 || reveal.width() > visible.width() || reveal.height() > visible.height()) return null
        return reveal
    }

    override fun requestChildFocus(child: View, focused: View) {
        super.requestChildFocus(child, focused)
        if (focused === editor && editor.revealOnFocusHint) {
            // ScrollView reveals a focused descendant directly, without the editor's
            // rectangle callback. Extend that handoff only for a fitting, settled field.
            val rectangle = Rect()
            editor.getDrawingRect(rectangle)
            fittingNameReveal(editor, rectangle)?.let { editor.requestRectangleOnScreen(it, true) }
        }
    }

    fun bind(enabled: Boolean, error: String?) {
        if (nameWatcher == null) return
        if (colors != theme.colors) {
            colors = theme.colors
            group.bindPalette(colors)
        }
        if (editor.isEnabled != enabled) field.setEditorEnabled(enabled)
        field.setError(error)
        if (enabled && hasWindowFocus() && draft.editingAccount == account) restoreEditing()
    }

    fun captureSelection() {
        if (nameWatcher == null) return
        draft.start = editor.selectionStart.coerceIn(0, draft.name.length)
        draft.end = editor.selectionEnd.coerceIn(0, draft.name.length)
    }

    fun isEditing() = editor.isEnabled && editor.hasFocus() &&
        ViewCompat.getRootWindowInsets(editor)?.isVisible(WindowInsetsCompat.Type.ime()) == true

    override fun onWindowFocusChanged(hasWindowFocus: Boolean) {
        super.onWindowFocusChanged(hasWindowFocus)
        if (nameWatcher != null && hasWindowFocus && editor.isEnabled && draft.editingAccount == account) restoreEditing()
    }

    private fun restoreEditing() {
        if (!editor.requestFocus()) return
        editor.setSelection(draft.start, draft.end)
        cancelEditingRestore()
        ViewCompat.getWindowInsetsController(editor)?.show(WindowInsetsCompat.Type.ime())
    }

    override fun dispatchTouchEvent(event: MotionEvent): Boolean {
        if (nameWatcher != null && event.actionMasked == MotionEvent.ACTION_DOWN) cancelEditingRestore()
        return super.dispatchTouchEvent(event)
    }

    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        if (nameWatcher != null && event.action == KeyEvent.ACTION_DOWN) cancelEditingRestore()
        return super.dispatchKeyEvent(event)
    }

    override fun close() {
        nameWatcher?.let(editor::removeTextChangedListener)
        nameWatcher = null
        onEditingRestoreChanged?.invoke()
        onEditingRestoreChanged = null
    }
}
