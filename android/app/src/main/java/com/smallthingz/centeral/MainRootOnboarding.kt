package com.smallthingz.centeral

import android.Manifest
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.provider.Settings
import android.text.InputType
import android.text.method.PasswordTransformationMethod
import android.view.Gravity
import android.view.KeyEvent
import android.view.View
import android.view.inputmethod.EditorInfo
import android.widget.FrameLayout
import android.widget.LinearLayout
import androidx.activity.ComponentActivity
import androidx.activity.result.contract.ActivityResultContracts
import androidx.core.content.ContextCompat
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
) : AutoCloseable {
    private var state = accountOwner.snapshot()
    private var transition = TransferAccountTransition(null, null)
    private var coordinator: TransferAccountCoordinator? = null
    private var callbacks = OnboardingCallbacks(accountOwner, state.identity, state.accountGeneration)
    private var active = false
    private var closed = false
    private var waitingForWindow = false
    private var joinOpen = saved?.getBoolean("onboarding.joinOpen") == true
    private var cameraSettingsRequired = saved?.getBoolean("onboarding.cameraSettings") == true
    private var scannerGeneration = saved?.takeIf { it.containsKey("onboarding.scannerGeneration") }
        ?.getLong("onboarding.scannerGeneration")
    private var settingsGeneration = saved?.takeIf { it.containsKey("onboarding.settingsGeneration") }
        ?.getLong("onboarding.settingsGeneration")
    private var retryVisible = saved?.getBoolean("onboarding.retry") == true
    private var joinError: String? = null
    private var form: Form? = null

    // Stable keys are present during bootstrap and on every destination after recreation.
    private val settings = activity.activityResultRegistry.register(
        "centeral.onboarding.cameraSettings", activity, ActivityResultContracts.StartActivityForResult(),
    ) {
        val ticket = settingsGeneration
        settingsGeneration = null
        if (acceptResult(ticket)) {
            cameraSettingsRequired = !cameraGranted()
            joinError = if (cameraSettingsRequired) {
                "Camera access is still off. Allow Camera in settings or enter the pairing code."
            } else null
        }
        renderForm()
    }
    private val scanner = activity.activityResultRegistry.register(
        "centeral.onboarding.scanner", activity, ActivityResultContracts.StartActivityForResult(),
    ) { result ->
        val ticket = scannerGeneration
        scannerGeneration = null
        if (acceptResult(ticket)) {
            val data = result.data
            val contents = data?.getStringExtra(QrScannerActivity.EXTRA_RESULT)
            if (!contents.isNullOrBlank()) {
                drafts.editInvite(contents, fromScanner = true)
                joinError = null
                cameraSettingsRequired = false
            } else {
                data?.getStringExtra(QrScannerActivity.EXTRA_ERROR)?.let {
                    joinError = it
                    cameraSettingsRequired = data.getBooleanExtra(QrScannerActivity.EXTRA_CAMERA_SETTINGS_REQUIRED, false)
                }
            }
        }
        renderForm()
    }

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

    private fun cameraGranted() =
        ContextCompat.checkSelfPermission(activity, Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED

    private fun acceptResult(ticket: Long?): Boolean {
        if (closed || !joinOpen || !callbacks.acceptsResult(ticket)) return false
        val current = accountOwner.snapshot()
        if (current.identity?.authenticated == true || current.dashboard.cleanupPending) return false
        // The registry can deliver at ON_START before the root's first subscription emission.
        val transfers = coordinator ?: TransferAccountCoordinator.get(activity)
        return !transfers.snapshot().cleanupPending
    }

    private fun clearJoinDraft() {
        scannerGeneration = null
        settingsGeneration = null
        cameraSettingsRequired = false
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
        out.putBoolean("onboarding.cameraSettings", cameraSettingsRequired)
        scannerGeneration?.let { out.putLong("onboarding.scannerGeneration", it) }
        settingsGeneration?.let { out.putLong("onboarding.settingsGeneration", it) }
        out.putBoolean("onboarding.retry", retryVisible)
        out.putInt("onboarding.scroll", scroll.saveScrollPosition())
    }

    override fun close() {
        if (closed) return
        closed = true
        active = false
        callbacks.close()
        closeForm()
        scanner.unregister()
        settings.unregister()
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
        private val scan = ui.button("Scan QR code") {}
        private val ready = ui.text("Pairing details ready")
        private val scannedError = ui.text("", tone = CenteralTextTone.ERROR)
        private val manual = ui.button("Enter a code instead", tier = CenteralButtonTier.TEXT) {}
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
            scannedError.accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
            val size = (20 * ui.environment.textDensity.density).roundToInt()
            progressHost.layoutParams = LinearLayout.LayoutParams(size, size)
            waiting.accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
            bindProgressPalette()
        }

        override fun populate(body: LinearLayout) {
            for (child in listOf(scan, ready, scannedError, manual, field, waiting)) body.addView(child)
        }

        override fun bind() {
            bindAdmission()
            val gate = callbacks
            val scanned = drafts.scanned
            val message = joinError ?: externalError
            val label = when {
                cameraSettingsRequired -> "Camera settings"
                scanned -> "Scan another QR code"
                else -> "Scan QR code"
            }
            ui.bindButton(scan, label, canSubmit(gate) && scannerGeneration == null && settingsGeneration == null) {
                if (form === this && canSubmit(gate) && scannerGeneration == null && settingsGeneration == null) launchCamera()
            }
            ready.isVisible = scanned
            scannedError.isVisible = scanned && message != null
            scannedError.setText(if (scanned) message.orEmpty() else "")
            manual.isVisible = scanned
            ui.bindButton(manual, "Enter a code instead", draftEnabled()) {
                if (form === this && gate.controls().draftEnabled) {
                    drafts.editInvite("")
                    joinError = null
                    bind()
                    field.editor.requestFocus()
                }
            }
            field.isVisible = !scanned
            ui.bindField(field, if (scanned) "" else drafts.invite) {
                if (form === this && !drafts.scanned && gate.controls().draftEnabled) {
                    drafts.editInvite(it)
                    joinError = null
                    field.setError(externalError)
                }
            }
            field.setError(if (scanned) null else message)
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
            ui.bindButton(confirm, submitLabel, canSubmit(gate)) {
                if (form === this && canSubmit(gate)) {
                    val invite = drafts.invite
                    if (invite.isBlank()) {
                        joinError = "Scan or enter an invite"
                        bind()
                    } else {
                        submit(AccountOperation.Join) {
                            RustBridge.nativeJoinDeviceInvite(invite, Build.MODEL.orEmpty(), "Android")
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

        private fun launchCamera() {
            val failure = launchCameraRecovery(cameraSettingsRequired, ::cameraGranted, launchScanner = {
                scannerGeneration = state.accountGeneration
                scanner.launch(Intent(activity, QrScannerActivity::class.java))
            }, launchSettings = {
                settingsGeneration = state.accountGeneration
                settings.launch(Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS,
                    Uri.fromParts("package", activity.packageName, null)))
            })
            if (failure != null) {
                scannerGeneration = null
                settingsGeneration = null
                joinError = failure
            }
            bind()
        }
    }
}
