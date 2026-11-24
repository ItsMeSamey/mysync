package com.smallthingz.centeralssh

import android.content.Context
import android.content.res.ColorStateList
import android.graphics.Typeface
import android.os.Build
import android.util.TypedValue
import android.view.inputmethod.InputMethodManager
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.ime
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.runtime.withFrameNanos
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.toArgb
import androidx.compose.ui.focus.FocusDirection
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView

/** Content only: inherits the parent appearance and reserves no permanent multi-row keyboard. */
@Composable
internal fun TerminalInteractiveEditor(
    input: TerminalInteractiveInput,
    lease: TerminalInputLease?,
    enabled: Boolean,
    focus: TerminalEditorFocusState,
    focusHost: Any,
    resumed: Boolean,
    windowFocused: Boolean,
    isCurrent: () -> Boolean,
    modifier: Modifier = Modifier,
    compact: Boolean = false,
    displayError: String? = null,
    onFocusChanged: (Boolean) -> Unit = {},
    onLocalScroll: (Boolean) -> Boolean = { false },
    restorationEligible: Boolean = enabled,
) {
    val context = LocalContext.current
    val density = LocalDensity.current
    val focusManager = LocalFocusManager.current
    val colors = MaterialTheme.colorScheme
    val fontSize = MaterialTheme.typography.bodyMedium.fontSize
    val queueState = input.queue.state
    var nativeView by remember(input, focusHost) { mutableStateOf<NativeTerminalInputView?>(null) }
    var focused by remember(input, focusHost) { mutableStateOf(false) }
    var showKeys by remember(input, focusHost) { mutableStateOf(false) }
    val imeVisible = WindowInsets.ime.getBottom(density) > 0
    val currentIdentityCheck by rememberUpdatedState(isCurrent)
    val currentFocusCallback by rememberUpdatedState(onFocusChanged)
    val currentLocalScroll by rememberUpdatedState(onLocalScroll)
    val admitted = enabled && lease != null && queueState.lease === lease && isCurrent() && resumed && windowFocused
    fun requestEditor(): NativeTerminalInputView? {
        if (!enabled || !resumed || !windowFocused || !currentIdentityCheck()) return null
        val view = nativeView ?: return null
        if (!view.hasFocus()) view.requestFocus()
        return view
    }
    fun key(name: String, code: Int) {
        requestEditor()?.sendKey(TerminalInputAction.Key(name, code))
    }
    SideEffect { focus.observe(focusHost, input, focused, imeVisible, enabled && resumed && isCurrent()) }
    DisposableEffect(input, focusHost) {
        onDispose {
            nativeView?.releaseInput(input)
            focus.observe(focusHost, input, false, false, false)
        }
    }
    LaunchedEffect(input, focusHost, nativeView, admitted, restorationEligible) {
        if (admitted && focus.validateRestoration(focusHost, input, restorationEligible && currentIdentityCheck())) {
            withFrameNanos { }
            if (focus.takeRestoration(focusHost, input, restorationEligible && currentIdentityCheck(), admitted)) {
                val view = nativeView
                if (view != null && view.requestFocus()) {
                    (context.getSystemService(Context.INPUT_METHOD_SERVICE) as? InputMethodManager)
                        ?.showSoftInput(view, InputMethodManager.SHOW_IMPLICIT)
                }
            }
        }
    }
    Surface(modifier, tonalElevation = 2.dp) {
        Column(Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = if (compact) 2.dp else 6.dp),
            verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(4.dp),
                verticalAlignment = Alignment.CenterVertically) {
                AndroidView(
                    factory = { viewContext ->
                        NativeTerminalInputView(viewContext).also { nativeView = it }
                    },
                    update = { view ->
                        view.onTerminalFocusChanged = {
                            focused = it
                            currentFocusCallback(it)
                        }
                        view.onLocalScroll = { currentIdentityCheck() && currentLocalScroll(it) }
                        view.onLeaveTerminal = { backwards ->
                            focusManager.moveFocus(if (backwards) FocusDirection.Previous else FocusDirection.Next)
                        }
                        view.isCurrent = { focus.isHostActive(focusHost) && currentIdentityCheck() }
                        view.bind(input, lease, admitted)
                        view.typeface = Typeface.MONOSPACE
                        view.setTextSize(TypedValue.COMPLEX_UNIT_PX, with(density) { fontSize.toPx() })
                        view.setTextColor(colors.onSurface.toArgb())
                        view.setHintTextColor(colors.onSurfaceVariant.toArgb())
                        view.highlightColor = colors.primary.copy(alpha = 0.35f).toArgb()
                        if (Build.VERSION.SDK_INT >= 29) {
                            // Public per-view APIs: mutate this editor's drawable instances only.
                            view.textCursorDrawable?.mutate()?.setTint(colors.primary.toArgb())
                            view.textSelectHandle?.mutate()?.setTint(colors.primary.toArgb())
                            view.textSelectHandleLeft?.mutate()?.setTint(colors.primary.toArgb())
                            view.textSelectHandleRight?.mutate()?.setTint(colors.primary.toArgb())
                        }
                        view.backgroundTintList = ColorStateList.valueOf(
                            if (view.hasFocus()) colors.primary.toArgb() else colors.outline.toArgb())
                        view.maxLines = if (compact) 1 else 2
                    },
                    modifier = Modifier.weight(1f).heightIn(min = 48.dp),
                    onRelease = { view -> view.releaseInput(input) },
                )
                TextButton(enabled = admitted && queueState.canAccept,
                    onClick = { key("Enter", 13) }) { Text("Enter") }
                TextButton(enabled = admitted, onClick = { showKeys = !showKeys }) {
                    Text(if (showKeys) "Hide keys" else "Keys")
                }
            }
            if (showKeys) {
                // Explicitly expanded, horizontally scrollable, one row even with a landscape IME.
                Row(Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()),
                    horizontalArrangement = Arrangement.spacedBy(2.dp)) {
                    TextButton(enabled = admitted && queueState.canAccept,
                        onClick = { requestEditor()?.let { input.toggleCtrl() } }) {
                        Text(if (input.ctrl) "Ctrl on" else "Ctrl")
                    }
                    TextButton(enabled = admitted && queueState.canAccept,
                        onClick = { requestEditor()?.let { input.toggleAlt() } }) {
                        Text(if (input.alt) "Alt on" else "Alt")
                    }
                    val keys = listOf("Esc" to ("Escape" to 27), "Tab" to ("Tab" to 9),
                        "Left" to ("ArrowLeft" to 37), "Up" to ("ArrowUp" to 38),
                        "Down" to ("ArrowDown" to 40), "Right" to ("ArrowRight" to 39),
                        "Backspace" to ("Backspace" to 8), "Delete" to ("Delete" to 46),
                        "Home" to ("Home" to 36), "End" to ("End" to 35),
                        "Page up" to ("PageUp" to 33), "Page down" to ("PageDown" to 34)) +
                        (1..12).map { "F$it" to ("F$it" to (111 + it)) }
                    keys.forEach { (label, action) ->
                        TextButton(enabled = admitted && queueState.canAccept,
                            onClick = { key(action.first, action.second) }) { Text(label) }
                    }
                }
            }
            val error = input.error ?: displayError
            error?.let {
                Text(it, style = MaterialTheme.typography.bodySmall, color = colors.error,
                    modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite })
            }
            if (showKeys) Text("Ctrl + Alt + Tab moves to app controls. Ctrl and Alt buttons apply to the next key.",
                style = MaterialTheme.typography.bodySmall)
        }
    }
}
