package com.smallthingz.centeral

import android.os.Build
import android.os.Bundle
import android.text.InputType
import android.text.method.PasswordTransformationMethod
import android.view.Gravity
import android.view.KeyEvent
import android.view.View
import android.view.inputmethod.EditorInfo
import android.widget.FrameLayout
import android.widget.LinearLayout
import androidx.activity.ComponentActivity
import androidx.core.view.doOnAttach
import androidx.core.view.isVisible
import com.smallthingz.centeral.nativeui.CenteralButtonTier
import com.smallthingz.centeral.nativeui.CenteralNativeDialog
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import com.smallthingz.centeral.nativeui.CenteralTextTone
import com.smallthingz.centeral.transfer.TransferAccountCoordinator
import com.smallthingz.centeral.transfer.TransferAccountTransition
import smallthingz.ui.MotionDurationScale
import smallthingz.ui.components.NativeForeground
import smallthingz.ui.components.NativeIndeterminateLinearProgress
import smallthingz.ui.components.NativeLabeledTextField
import smallthingz.ui.reverb.onboarding.ReverbOnboardingScreenLayout
import smallthingz.ui.runtime.MonotonicFrameClock
import smallthingz.ui.text.NativeTypographyRole
import kotlin.math.roundToInt

internal class MainRootOnboarding(
    private val activity: ComponentActivity,
    private val ui: CenteralNativeUi,
    saved: Bundle?,
    private val drafts: OnboardingDrafts,
    private val accountOwner: AccountOperationOwner<Identity>,
    private val localNetwork: LocalNetworkConsent,
) : AutoCloseable {
    private var state = accountOwner.snapshot()
    private var transition = TransferAccountTransition(null, null)
    private var coordinator: TransferAccountCoordinator? = null
    private var callbacks = OnboardingCallbacks(accountOwner, state.identity, state.accountGeneration)
    private var active = false
    private var closed = false
    private var waitingForWindow = false
    private var joinOpen = saved?.getBoolean("onboarding.joinOpen") == true
    private var retryVisible = saved?.getBoolean("onboarding.retry") == true
    private var joinError: String? = null
    private var form: Form? = null

    private val mark = CenteralMark(activity, ui.environment.palette,
        slot = CenteralMark.Slot.Welcome(ui.environment.appearance.typography[NativeTypographyRole.DISPLAY_SMALL].lineHeight))
    private val loading = ReverbOnboardingScreenLayout.createLoading(activity, ui.environment, ui.scope)
    private val paletteObserver = ui.observePalette {
        mark.bind(ui.environment.palette)
        ReverbOnboardingScreenLayout.bindLoading(loading, ui.environment)
    }
    private val heading = ui.text(activity.getString(R.string.app_name), NativeTypographyRole.HEADLINE_MEDIUM)
    private val tagline = ui.text("One account. Every device.", tone = CenteralTextTone.MUTED)
    private val operationLabel = ui.text("", tone = CenteralTextTone.MUTED)
    private val create = ui.button("Create account") {}
    private val join = ui.button("Connect to a device", tier = CenteralButtonTier.OUTLINED) {}
    private val restore = ui.button("Restore with recovery key", tier = CenteralButtonTier.TEXT) {}
    private val retry = ui.button("Retry opening account", tier = CenteralButtonTier.TEXT) {}
    private val error = ui.text("", tone = CenteralTextTone.ERROR)
    private val clearError = ui.button("Dismiss", tier = CenteralButtonTier.TEXT) {}
    private val page = ui.column(
        mark, heading, tagline, operationLabel, create, join, restore, retry, error, clearError, gapDp = 0,
    )
    private val scroll = ui.scroll(page, saved?.getInt("onboarding.scroll") ?: 0)
    val view: View = FrameLayout(activity).apply {
        val inset = (24 * activity.resources.displayMetrics.density).roundToInt()
        addView(scroll, FrameLayout.LayoutParams(-1, -1).apply {
            setMargins(inset, inset, inset, inset)
        })
        val size = (40 * ui.environment.textDensity.density).roundToInt()
        addView(loading, FrameLayout.LayoutParams(size, size, Gravity.CENTER))
    }

    init {
        val density = activity.resources.displayMetrics.density
        page.gravity = Gravity.CENTER
        scroll.viewport.isFillViewport = true
        mark.layoutParams.width = LinearLayout.LayoutParams.WRAP_CONTENT
        heading.layoutParams.width = LinearLayout.LayoutParams.WRAP_CONTENT
        tagline.layoutParams.width = LinearLayout.LayoutParams.WRAP_CONTENT
        restore.layoutParams.width = LinearLayout.LayoutParams.WRAP_CONTENT
        retry.layoutParams.width = LinearLayout.LayoutParams.WRAP_CONTENT

        (mark.layoutParams as LinearLayout.LayoutParams).bottomMargin = (18 * density).roundToInt()
        (tagline.layoutParams as LinearLayout.LayoutParams).bottomMargin = (36 * density).roundToInt()
        (operationLabel.layoutParams as LinearLayout.LayoutParams).bottomMargin = (12 * density).roundToInt()
        (join.layoutParams as LinearLayout.LayoutParams).topMargin = (10 * density).roundToInt()
        (error.layoutParams as LinearLayout.LayoutParams).topMargin = (12 * density).roundToInt()

        error.accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
        operationLabel.accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
        loading.contentDescription = "Checking account…"
        scroll.isVisible = false
    }

    private val operation get() = state.operation ?: transition.operation
    private val blocked get() = transition.cleanupPending || state.dashboard.cleanupPending
    private val busy get() = blocked || operation != null
    private val externalError get() = listOfNotNull(state.error, transition.error).distinct()
        .joinToString("\n").takeIf(String::isNotBlank)

    fun bind(
        state: AccountOperationState<Identity>,
        transition: TransferAccountTransition,
        transferAccounts: TransferAccountCoordinator,
    ) {
        if (closed) return
        drafts.observeAccount(state.identity?.authenticated, state.identity?.publicId)
        if (state.identity?.authenticated == true) {
            deactivate()
            return
        }
        if (!active || state.identity != this.state.identity || state.accountGeneration != this.state.accountGeneration) {
            callbacks.close()
            callbacks = OnboardingCallbacks(accountOwner, state.identity, state.accountGeneration)
        }
        this.state = state
        this.transition = transition
        coordinator = transferAccounts
        active = true
        if (blocked) clearJoinDraft()
        if (state.identity != null && externalError != null) retryVisible = true
        loading.isVisible = state.identity == null
        loading.setPresentationActive(loading.isVisible)
        scroll.isVisible = !loading.isVisible
        renderPage()
        renderForm()
    }

    private fun renderPage() {
        val gate = callbacks
        val message = when {
            blocked && operation == null -> "Finishing connection cleanup…"
            operation == AccountOperation.Join -> "Waiting for approval on an existing device"
            operation == AccountOperation.Restore -> "Restoring account…"
            operation == AccountOperation.Bootstrap -> "Checking account…"
            else -> "Applying account change…"
        }
        operationLabel.setText(message)
        operationLabel.isVisible = busy
        val enabled = !busy && gate.controls().submitEnabled
        ui.bindButton(create, if (busy) "Working…" else "Create account", enabled) {
            if (canSubmit(gate)) submit(AccountOperation.Create, RustBridge::nativeCreateAccount)
        }
        ui.bindButton(join, "Connect to a device", enabled) {
            if (canSubmit(gate)) {
                clearErrors()
                drafts.openJoin()
                joinOpen = true
                renderForm()
            }
        }
        ui.bindButton(restore, "Restore with recovery key", enabled) {
            if (canSubmit(gate)) {
                clearErrors()
                clearJoinDraft()
                joinOpen = false
                drafts.openRestore()
                renderForm()
            }
        }
        retry.isVisible = retryVisible
        ui.bindButton(retry, "Retry opening account", enabled) {
            if (canSubmit(gate)) accountOwner.reconcile()
        }
        val messageText = externalError
        error.isVisible = messageText != null
        error.setText(messageText.orEmpty())
        clearError.isVisible = messageText != null
        ui.bindButton(clearError, "Dismiss", gate.controls().draftEnabled) {
            if (gate.controls().draftEnabled) clearErrors()
        }
    }

    private fun canSubmit(gate: OnboardingCallbacks<Identity>): Boolean {
        val transfer = coordinator?.snapshot() ?: return false
        return active && !busy && gate.controls().submitEnabled && !transfer.cleanupPending &&
            transfer.operation == null && !accountOwner.snapshot().dashboard.cleanupPending
    }

    private fun clearErrors() {
        accountOwner.clearError()
        coordinator?.clearError()
    }

    private fun submit(kind: AccountOperation, nativeAction: () -> String) {
        coordinator?.submit(kind) { parseIdentity(nativeAction()) }
    }

    private fun clearJoinDraft() {
        joinError = null
        drafts.closeJoin()
    }

    private fun renderForm() {
        val showJoin = active && joinOpen && !blocked
        val showRestore = active && !showJoin && state.identity != null && drafts.restoreOpen
        val existing = form
        if (existing != null) {
            if (showJoin && existing is JoinForm || showRestore && existing is RestoreForm) {
                existing.bind()
                return
            }
            closeForm()
        }
        if (!showJoin && !showRestore) return
        val decor = activity.window.decorView
        if (!decor.isAttachedToWindow) {
            if (!waitingForWindow) {
                waitingForWindow = true
                decor.doOnAttach {
                    waitingForWindow = false
                    decor.post(::renderForm)
                }
            }
            return
        }
        val next = if (showJoin) JoinForm() else RestoreForm()
        form = next
        next.show()
        next.bind()
    }

    private fun closeForm() {
        val previous = form
        form = null
        previous?.close()
    }

    fun deactivate() {
        active = false
        loading.setPresentationActive(false)
        callbacks.close()
        closeForm()
        joinOpen = false
        clearJoinDraft()
        drafts.closeRestore()
        retryVisible = false
        scroll.scrollToPosition(0)
    }

    fun save(out: Bundle) {
        out.putBoolean("onboarding.joinOpen", joinOpen)
        out.putBoolean("onboarding.retry", retryVisible)
        out.putInt("onboarding.scroll", scroll.saveScrollPosition())
    }

    override fun close() {
        if (closed) return
        closed = true
        active = false
        callbacks.close()
        closeForm()
        loading.setPresentationActive(false)
        paletteObserver.close()
        ui.release(view)
        coordinator = null
    }

    private abstract inner class Form(
        private val title: String,
        protected val field: NativeLabeledTextField,
    ) : AutoCloseable {
        protected val confirm = ui.button("") {}
        private val cancel = ui.button("Cancel", tier = CenteralButtonTier.TEXT) { dismiss() }
        private var secureWindow: MainRootSecureWindow? = null
        private var dialog: CenteralNativeDialog? = null

        init {
            field.isSaveFromParentEnabled = false
            field.editor.isSaveEnabled = false
            field.editor.importantForAutofill = View.IMPORTANT_FOR_AUTOFILL_NO
            field.editor.imeOptions = field.editor.imeOptions or EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING
            field.supportingView.accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
        }

        protected abstract fun populate(body: LinearLayout)
        abstract fun bind()

        fun show() {
            secureWindow = MainRootSecureWindow(activity.window)
            try {
                dialog = ui.dialog(title, onDismiss = ::onDismissed, anchor = activity.window.decorView) {
                    body.isSaveFromParentEnabled = false
                    populate(body)
                    actions.addView(confirm)
                    actions.addView(cancel)
                }
            } catch (failure: Throwable) {
                closeForm()
                throw failure
            }
        }

        protected fun draftEnabled() = form === this && callbacks.controls().draftEnabled

        protected fun bindAdmission() {
            val editable = draftEnabled()
            field.isEnabled = editable
            ui.bindButton(cancel, "Cancel", editable) { dismiss() }
            dialog?.setDismissalAllowed(editable)
        }

        private fun dismiss() {
            if (draftEnabled()) dialog?.requestDismiss()
        }

        private fun onDismissed() {
            if (form !== this) return
            val allowed = draftEnabled()
            closeForm()
            if (allowed) {
                if (this is JoinForm) {
                    joinOpen = false
                    clearJoinDraft()
                } else drafts.closeRestore()
            } else renderForm()
        }

        override fun close() {
            dialog?.close()
            dialog = null
            field.editor.text?.clear()
            secureWindow?.close()
            secureWindow = null
        }
    }

    private inner class RestoreForm : Form("Restore account", ui.field("Recovery key", "", {})) {
        private var validation: String? = null

        init {
            field.editor.apply {
                setSingleLine(false)
                inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_PASSWORD or
                    InputType.TYPE_TEXT_FLAG_MULTI_LINE
                transformationMethod = PasswordTransformationMethod.getInstance()
                minLines = 2
                setOnKeyListener { v, key, event ->
                    if (key == KeyEvent.KEYCODE_TAB && !event.isCtrlPressed && !event.isAltPressed && !event.isMetaPressed) {
                        if (event.action == KeyEvent.ACTION_DOWN) {
                            v.parent?.focusSearch(v, if (event.isShiftPressed) View.FOCUS_BACKWARD else View.FOCUS_FORWARD)?.requestFocus()
                        }
                        true
                    } else false
                }
            }
        }

        override fun populate(body: LinearLayout) = body.addView(field)

        override fun bind() {
            bindAdmission()
            val gate = callbacks
            ui.bindField(field, drafts.recoveryKey) {
                if (form === this && gate.controls().draftEnabled) {
                    drafts.editRecoveryKey(it)
                    validation = null
                    bind()
                }
            }
            field.setError(validation ?: externalError)
            ui.bindButton(confirm, if (operation == AccountOperation.Restore) "Restoring…" else "Restore", canSubmit(gate)) {
                if (form === this && canSubmit(gate)) {
                    val secret = drafts.recoveryKey
                    if (secret.length == 64 && secret.all { it in "0123456789abcdefABCDEF" }) {
                        submit(AccountOperation.Restore) { RustBridge.nativeRestoreAccount(secret) }
                    } else {
                        validation = "Enter the 64-character hexadecimal key"
                        bind()
                    }
                }
            }
        }
    }

    private inner class JoinForm : Form("Connect device", ui.field("Pairing code", "", {})) {
        private val nearby = ui.button("Allow local network", tier = CenteralButtonTier.TEXT) {}
        private val progressHost = FrameLayout(activity)
        private val progress = ui.environment.let { env ->
            val scope = ui.scope
            NativeIndeterminateLinearProgress(
                activity, env.palette.primary, env.palette.secondaryContainer, env.textDensity.density,
                requireNotNull(scope.coroutineContext[MonotonicFrameClock]), scope,
                { scope.coroutineContext[MotionDurationScale]?.scaleFactor ?: 1f },
            ).apply { importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO }
        }
        private val waiting = ui.row(progressHost, ui.text("Waiting for approval on an existing device"))
        private val progressPalette = ui.observePalette(::bindProgressPalette)

        private fun bindProgressPalette() {
            val env = ui.environment
            NativeForeground.bindProgress(progress, env.palette.pageControls)
            progress.bindColors(env.palette.primary, env.palette.secondaryContainer, env.textDensity.density)
        }

        init {
            field.editor.inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
            field.editor.setSingleLine(true)
            field.setPlaceholder("CNT-XXXX-XXXX-XXXX-XXXX-XXXX")
            val size = (20 * ui.environment.textDensity.density).roundToInt()
            progressHost.layoutParams = LinearLayout.LayoutParams(size, size)
            waiting.accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
            bindProgressPalette()
        }

        override fun populate(body: LinearLayout) {
            for (child in listOf(field, nearby, waiting)) body.addView(child)
        }

        override fun bind() {
            bindAdmission()
            val gate = callbacks
            val message = joinError ?: externalError
            ui.bindField(field, drafts.invite) {
                if (form === this && gate.controls().draftEnabled) {
                    drafts.editInvite(it)
                    joinError = null
                    field.setError(externalError)
                }
            }
            field.setError(message)
            waiting.isVisible = operation == AccountOperation.Join
            // The linear indicator runs while attached. Mount it only for a pending approval.
            if (waiting.isVisible && progress.parent == null) {
                progressHost.addView(progress, FrameLayout.LayoutParams(-1, -2, Gravity.CENTER))
            } else if (!waiting.isVisible && progress.parent != null) {
                progressHost.removeView(progress)
            }
            val submitLabel = when {
                waiting.isVisible -> "Waiting…"
                busy -> "Checking…"
                else -> "Request access"
            }
            val owner = state.identity
            val generation = state.accountGeneration
            val originalCurrent = {
                form === this && callbacks === gate && canSubmit(gate) &&
                    accountOwner.snapshot().let { it.identity == owner && it.accountGeneration == generation }
            }
            nearby.isVisible = localNetwork.missing
            ui.bindButton(nearby, "Allow local network", canSubmit(gate) && !localNetwork.waiting) {
                localNetwork.explicitlyEnable(originalCurrent) { if (originalCurrent()) bind() }
            }
            ui.bindButton(confirm, submitLabel, canSubmit(gate) && !localNetwork.waiting) {
                if (originalCurrent()) {
                    val invite = drafts.invite
                    if (invite.isBlank()) {
                        joinError = "Enter a pairing code"
                        bind()
                    } else {
                        val originalInviteCurrent = { originalCurrent() && drafts.invite == invite }
                        localNetwork.forPairing(originalInviteCurrent) {
                            // The device connection was explicitly requested before the permission
                            // dialog. Denial leaves that exact original Internet-capable request.
                            if (originalInviteCurrent()) submit(AccountOperation.Join) {
                                RustBridge.nativeJoinDeviceInvite(invite, Build.MODEL.orEmpty(), "Android")
                            }
                        }
                    }
                }
            }
        }

        override fun close() {
            progressHost.removeAllViews()
            progressPalette.close()
            super.close()
        }
    }
}
