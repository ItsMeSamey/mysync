package com.smallthingz.centeralssh

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.ime
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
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
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.focus.onFocusChanged
import androidx.compose.ui.input.key.Key
import androidx.compose.ui.input.key.KeyEventType
import androidx.compose.ui.input.key.isCtrlPressed
import androidx.compose.ui.input.key.isShiftPressed
import androidx.compose.ui.input.key.key
import androidx.compose.ui.input.key.onPreviewKeyEvent
import androidx.compose.ui.input.key.type
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalSoftwareKeyboardController
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.unit.dp

@Composable
internal fun TerminalCommandEditor(
    input: TerminalCommandInput,
    focus: TerminalEditorFocusState,
    focusHost: Any,
    resumed: Boolean,
    windowFocused: Boolean,
    isCurrent: () -> Boolean,
    modifier: Modifier = Modifier,
    compact: Boolean = false,
    displayError: String? = null,
) {
    fun send() { if (isCurrent()) input.send() }
    fun endInput() { if (isCurrent()) input.endInput() }
    fun sendBlankLine() { if (isCurrent()) input.sendBlankLine() }
    val enabled = input.available && !input.inputEnded && isCurrent()
    val focusRequester = remember(input, focusHost) { FocusRequester() }
    var focused by remember(input, focusHost) { mutableStateOf(false) }
    val imeVisible = WindowInsets.ime.getBottom(LocalDensity.current) > 0
    val keyboard = LocalSoftwareKeyboardController.current
    val currentIdentityCheck by rememberUpdatedState(isCurrent)
    val eligible = !input.inputEnded && isCurrent()
    SideEffect {
        focus.observe(focusHost, input, focused, imeVisible, enabled && resumed)
    }
    DisposableEffect(input, focusHost) {
        onDispose { focus.observe(focusHost, input, false, false, false) }
    }
    LaunchedEffect(input, focusHost, input.available, resumed, windowFocused, eligible) {
        if (focus.validateRestoration(focusHost, input, eligible) &&
            input.available && resumed && windowFocused) {
            // Keep the handoff revocable until the attached field can actually request focus.
            withFrameNanos { }
            if (focus.takeRestoration(focusHost, input,
                    currentIdentityCheck() && !input.inputEnded, input.available)) {
                if (focusRequester.requestFocus()) keyboard?.show()
            }
        }
    }
    Surface(modifier, tonalElevation = 2.dp) {
        Column(Modifier.fillMaxWidth().verticalScroll(rememberScrollState()).padding(horizontal = 12.dp, vertical = 8.dp),
            verticalArrangement = Arrangement.spacedBy(4.dp)) {
            // Keep one field call site through IME resize; its Send action shares the same scroll position.
            if (input.inputEnded) {
                Text("Input ended. Remote output can still arrive.", style = MaterialTheme.typography.bodySmall)
            } else {
                Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalAlignment = Alignment.CenterVertically) {
                    OutlinedTextField(
                        value = input.draft,
                        onValueChange = { if (isCurrent()) input.edit(it) },
                        enabled = enabled,
                        label = { Text("Command") },
                        textStyle = MaterialTheme.typography.bodyMedium.copy(fontFamily = FontFamily.Monospace),
                        minLines = 1,
                        maxLines = if (compact) 1 else 3,
                        keyboardOptions = KeyboardOptions(autoCorrectEnabled = false, imeAction = ImeAction.Send),
                        keyboardActions = KeyboardActions(onSend = { send() }),
                        modifier = Modifier.weight(1f).focusRequester(focusRequester)
                            .onFocusChanged { focused = it.isFocused }.onPreviewKeyEvent { event ->
                            when {
                                (event.key == Key.Enter || event.key == Key.NumPadEnter) &&
                                    !event.isShiftPressed && input.draft.composition == null -> {
                                    if (event.type == KeyEventType.KeyDown) send()
                                    true
                                }
                                event.key == Key.D && event.isCtrlPressed -> {
                                    if (event.type == KeyEventType.KeyDown) endInput()
                                    true
                                }
                                else -> false
                            }
                        },
                    )
                    Button(enabled = enabled && input.canSend, onClick = ::send) { Text("Send") }
                }
            }
            input.error?.let {
                Text(it, color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall,
                    modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite })
            }
            displayError?.let {
                Text(it, color = MaterialTheme.colorScheme.error,
                    modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite })
            }
            if (!input.inputEnded) {
                Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    if (input.closesInput) TextButton(modifier = Modifier.weight(1f), enabled = enabled && input.canEndInput, onClick = ::endInput) { Text("End input") }
                    TextButton(modifier = Modifier.weight(1f), enabled = enabled && input.canSendBlankLine, onClick = ::sendBlankLine) { Text("Send blank line") }
                }
                Text(if (input.closesInput) "Pasted lines wait for Enter or Send. Send or clear the draft before End input."
                    else "Pasted lines wait for Enter or Send. Ctrl-D sends a terminal key after the draft is cleared.",
                    style = MaterialTheme.typography.bodySmall)
            }
            // The output region can collapse under a landscape IME; keep this limitation reachable here.
            Text(if (input.closesInput) "Command streams only; job control and full-screen apps are unavailable."
                else "PTY session with native command entry.",
                style = MaterialTheme.typography.bodySmall)
        }
    }
}
