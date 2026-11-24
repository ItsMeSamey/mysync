package com.smallthingz.centeralssh

/** A transient editing handoff across configuration recreation, never ordinary app return. */
internal class TerminalEditorFocusState {
    private var host: Any? = null
    private var resumed = false
    private var windowFocused = false
    private var editingInput: Any? = null
    private var restoringInput: Any? = null

    fun attachHost(token: Any) {
        host = token
        resumed = false
        windowFocused = false
        editingInput = null
    }

    fun resumeHost(token: Any) {
        if (host === token) resumed = true
    }

    /** Actual-entry guard for queued native input, including the pre-recomposition pause window. */
    fun isHostActive(token: Any): Boolean = host === token && resumed && windowFocused

    fun windowFocusChanged(token: Any, focused: Boolean) {
        if (host !== token) return
        // The retiring window can lose focus after its configuration pause snapshot.
        if (resumed && windowFocused && !focused) restoringInput = null
        windowFocused = focused
    }

    fun observe(token: Any, input: Any, focused: Boolean, imeVisible: Boolean, eligible: Boolean) {
        if (host !== token || !resumed) return
        if (focused && imeVisible && eligible) {
            editingInput = input
            // Editing has already resumed normally; a pending automatic handoff is unnecessary.
            if (restoringInput === input) restoringInput = null
        } else if (editingInput === input) {
            editingInput = null
        }
    }

    fun pauseHost(token: Any, changingConfigurations: Boolean) {
        if (host !== token) return
        restoringInput = if (resumed && windowFocused && changingConfigurations) editingInput else null
        resumed = false
        editingInput = null
    }

    fun validateRestoration(token: Any, input: Any, eligible: Boolean): Boolean {
        if (host !== token || restoringInput == null) return false
        if (restoringInput !== input || !eligible) {
            restoringInput = null
            return false
        }
        return true
    }

    fun takeRestoration(token: Any, input: Any, eligible: Boolean, ready: Boolean): Boolean {
        if (!validateRestoration(token, input, eligible) || !resumed || !windowFocused || !ready) return false
        restoringInput = null
        return true
    }
}
