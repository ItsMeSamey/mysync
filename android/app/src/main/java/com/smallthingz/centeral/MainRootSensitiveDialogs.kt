package com.smallthingz.centeral

import android.graphics.Bitmap
import android.graphics.Color
import android.graphics.Typeface
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.view.Gravity
import android.view.View
import android.view.Window
import android.view.WindowManager
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.TextView
import androidx.activity.ComponentActivity
import androidx.core.view.doOnAttach
import androidx.core.view.isVisible
import androidx.lifecycle.DefaultLifecycleObserver
import androidx.lifecycle.LifecycleOwner
import com.google.zxing.BarcodeFormat
import com.google.zxing.qrcode.QRCodeWriter
import com.smallthingz.centeral.nativeui.CenteralButtonTier
import com.smallthingz.centeral.nativeui.CenteralNativeDialog
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import com.smallthingz.centeral.nativeui.CenteralTextTone
import kotlinx.coroutines.Job
import kotlinx.coroutines.launch
import org.json.JSONObject
import java.util.WeakHashMap
import kotlin.math.roundToInt

/** A Reverb sheet inherits its anchor window's secure flag when it is shown. */
internal class MainRootSecureWindow(private val window: Window) : AutoCloseable {
    private class Hold(val owned: Boolean, var count: Int)
    private companion object {
        val holds = WeakHashMap<Window, Hold>()
        const val FLAG = WindowManager.LayoutParams.FLAG_SECURE
    }

    private var closed = false

    init {
        val hold = holds.getOrPut(window) { Hold(window.attributes.flags and FLAG == 0, 0) }
        if (hold.count++ == 0 && hold.owned) window.addFlags(FLAG)
    }

    override fun close() {
        if (closed) return
        closed = true
        val hold = holds.getValue(window)
        if (--hold.count == 0) {
            holds.remove(window)
            if (hold.owned) window.clearFlags(FLAG)
        }
    }
}

internal class MainRootSensitiveDialogs(
    private val activity: ComponentActivity,
    private val ui: CenteralNativeUi,
    private val accountOwner: AccountOperationOwner<Identity>,
    private val dashboardToken: Any,
    private val transferReady: () -> Boolean,
    private val exportOwnerCurrent: (AccountOperationState<Identity>) -> Boolean,
) : AutoCloseable {
    private var identity: Identity? = null
    private var accountGeneration = -1L
    private var invite: String? = null
    private var exportAccountReady = false
    private var isCurrent: (String) -> Boolean = { false }
    private var discardInvite: () -> Unit = {}
    private var exportSheet: ExportSheet? = null
    private var inviteSheet: InviteSheet? = null
    private var closed = false
    private var waitingForWindow = false

    fun bind(
        identity: Identity,
        invite: String?,
        exportAccountReady: Boolean,
        isCurrent: (String) -> Boolean,
        discardInvite: () -> Unit,
    ) {
        if (closed) return
        val generation = accountOwner.snapshot().accountGeneration
        if (identity != this.identity || generation != accountGeneration) {
            closeInvite()
            closeExport()
        }
        this.identity = identity
        this.accountGeneration = generation
        this.invite = invite
        this.exportAccountReady = exportAccountReady
        this.isCurrent = isCurrent
        this.discardInvite = discardInvite
        if (!exportAccountReady || invite != null) closeExport()
        if (inviteSheet?.payload != invite || invite != null && !isCurrent(invite)) closeInvite()
        showInviteIfReady()
    }

    private fun showInviteIfReady() {
        val payload = invite ?: return
        if (closed || inviteSheet != null || !isCurrent(payload)) return
        val decor = activity.window.decorView
        if (!decor.isAttachedToWindow) {
            if (!waitingForWindow) {
                waitingForWindow = true
                decor.doOnAttach {
                    waitingForWindow = false
                    decor.post(::showInviteIfReady)
                }
            }
            return
        }
        val parsed = runCatching {
            val json = JSONObject(payload)
            json.getString("code") to json.getLong("expires_at")
        }.getOrNull()
        if (parsed == null) {
            discardInvite()
            return
        }
        inviteSheet = InviteSheet(payload, parsed.first, parsed.second).also { it.show() }
    }

    fun openExport() {
        if (!exportAllowed(requireDashboardIdle = true) || exportSheet != null || invite != null) return
        exportSheet = ExportSheet(checkNotNull(identity)).also { it.show() }
    }

    private fun exportAllowed(
        state: AccountOperationState<Identity> = accountOwner.snapshot(),
        requireDashboardIdle: Boolean = false,
    ): Boolean {
        return !closed && exportAccountReady && identity?.authenticated == true && state.identity == identity &&
            state.accountGeneration == accountGeneration && state.operation == null && !state.dashboard.cleanupPending &&
            (!requireDashboardIdle || state.dashboard.operation == null) && exportOwnerCurrent(state) && transferReady()
    }

    private fun closeInvite() {
        val sheet = inviteSheet
        inviteSheet = null
        sheet?.close()
    }

    private fun closeExport() {
        val sheet = exportSheet
        exportSheet = null
        sheet?.close()
    }

    override fun close() {
        closed = true
        closeInvite()
        closeExport()
        invite = null
        identity = null
        isCurrent = { false }
        discardInvite = {}
    }

    private abstract inner class Sheet : AutoCloseable {
        protected var dialog: CenteralNativeDialog? = null
        private var guard: MainRootSecureWindow? = null
        private var paletteObserver: AutoCloseable? = null

        protected fun showSecure(title: String, dismiss: () -> Unit, content: CenteralNativeDialog.() -> Unit) {
            guard = MainRootSecureWindow(activity.window)
            try {
                dialog = ui.dialog(title, onDismiss = dismiss, anchor = activity.window.decorView, content = content)
            } catch (failure: Throwable) {
                close()
                throw failure
            }
        }

        protected fun monospace(): TextView = TextView(activity).apply {
            typeface = Typeface.MONOSPACE
            textSize = 16f
            isSaveEnabled = false
            fun applyColor() = setTextColor(ui.environment.palette.onSurface)
            applyColor()
            paletteObserver = ui.observePalette(::applyColor)
        }

        override fun close() {
            dialog?.close()
            dialog = null
            paletteObserver?.close()
            paletteObserver = null
            guard?.close()
            guard = null
        }
    }

    private inner class ExportSheet(private val expected: Identity) : Sheet() {
        private var revealJob: Job? = null
        private var secret: String? = null
        private val value = monospace()
        private val reveal = ui.button("Reveal key", tier = CenteralButtonTier.OUTLINED) { reveal() }
        private val copy = ui.button("Copy") { copy() }
        private val error = ui.text("", tone = CenteralTextTone.ERROR).apply {
            accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
            isVisible = false
        }
        private val copyNotice = ui.text(
            "Copy is disabled on Android 8–9 because other apps can read the system clipboard.",
            tone = CenteralTextTone.MUTED,
        )

        fun show() {
            copy.isVisible = false
            value.isVisible = false
            copyNotice.isVisible = false
            showSecure("Recovery key", ::closeExport) {
                body.addView(ui.text("Anyone with this key controls your account."))
                body.addView(reveal)
                body.addView(value)
                body.addView(copyNotice)
                body.addView(error)
                actions.addView(copy)
                actions.addView(ui.button("Close", tier = CenteralButtonTier.TEXT) { requestDismiss() })
            }
        }

        private fun reveal() {
            val captured = accountOwner.snapshot()
            if (exportSheet !== this || !exportAllowed(captured) || revealJob?.isActive == true || secret != null) return
            error.isVisible = false
            ui.bindButton(reveal, "Revealing…", enabled = false) {}
            revealJob = ui.scope.launch {
                val result = accountOwner.readExportIfCurrent(expected, dashboardToken, captured, transferReady) {
                    RustBridge.nativeExportSecret()
                }
                if (exportSheet !== this@ExportSheet) return@launch
                // An accepted animated exit can still own the sheet when the read returns.
                // Drop that result; an interrupted exit can offer a fresh explicit Reveal.
                if (dialog?.isDismissalPending == false) {
                    if (result == null || accountOwner.snapshot() !== captured || !exportAllowed(captured)) {
                        showError("Account state changed. Close this dialog and try again.")
                    } else {
                        result.onSuccess {
                            secret = it
                            value.text = it
                            value.isVisible = true
                            reveal.isVisible = false
                            copy.isVisible = Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q
                            copyNotice.isVisible = !copy.isVisible
                        }.onFailure { showError(it.message ?: "Could not reveal recovery key") }
                    }
                }
                ui.bindButton(reveal, "Reveal key", enabled = exportAllowed()) { reveal() }
            }
        }

        private fun copy() {
            val key = secret ?: return
            if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q || exportSheet !== this || !exportAllowed()) return
            if (ProcessRecoveryClipboard.copy(activity, key)) dialog?.requestDismiss()
            else showError("Could not copy recovery key. Try again.")
        }

        private fun showError(message: String) {
            error.setText(message)
            error.isVisible = true
        }

        override fun close() {
            revealJob?.cancel()
            secret = null
            value.text = ""
            super.close()
        }
    }

    private inner class InviteSheet(val payload: String, code: String, private val expiresAt: Long) : Sheet() {
        private val handler = Handler(Looper.getMainLooper())
        private val tick = Runnable { refresh() }
        private val resumeObserver = object : DefaultLifecycleObserver {
            override fun onResume(owner: LifecycleOwner) = refresh()
        }
        private val qr = ImageView(activity).apply {
            contentDescription = "Device invitation QR code"
            scaleType = ImageView.ScaleType.FIT_CENTER
            val side = (220f * resources.displayMetrics.density).roundToInt()
            layoutParams = LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, side).apply {
                bottomMargin = (12f * resources.displayMetrics.density).roundToInt()
            }
        }
        private val value = monospace().apply {
            text = code
            gravity = Gravity.CENTER
        }
        private val remaining = ui.text("", tone = CenteralTextTone.MUTED)
        private val expired = ui.text("Expired", tone = CenteralTextTone.ERROR)
        private val expiredNotice = ui.text("This invite has expired. Close it and create a new one before pairing.",
            tone = CenteralTextTone.MUTED)
        private val copyNotice = ui.text(
            "Copy is disabled on Android 8–9 because other apps can read the system clipboard. Enter the code on the other device.",
            tone = CenteralTextTone.MUTED,
        )
        private val feedback = ui.text("Invitation copied", tone = CenteralTextTone.MUTED)
        private val copyError = ui.text("Could not copy invitation. Try again.", tone = CenteralTextTone.ERROR)
        private val copy = ui.button("Copy invitation", tier = CenteralButtonTier.TEXT) { copyInvitation() }

        private fun copyInvitation() {
            if (inviteSheet === this) {
                val success = copyDeviceInvite(activity, payload, expiresAt, { isCurrent(payload) })
                feedback.isVisible = success
                copyError.isVisible = !success
                refresh()
            }
        }

        fun show() {
            if (System.currentTimeMillis() < expiresAt) {
                val matrix = QRCodeWriter().encode(payload, BarcodeFormat.QR_CODE, 256, 256)
                val pixels = IntArray(matrix.width * matrix.height) { i ->
                    if (matrix[i % matrix.width, i / matrix.width]) Color.BLACK else Color.WHITE
                }
                qr.setImageBitmap(Bitmap.createBitmap(pixels, matrix.width, matrix.height, Bitmap.Config.ARGB_8888))
                (qr.drawable as? android.graphics.drawable.BitmapDrawable)?.setFilterBitmap(false)
            }
            feedback.isVisible = false
            copyError.isVisible = false
            feedback.accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
            copyError.accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
            expired.accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
            refresh()
            showSecure("Add device", {
                if (inviteSheet === this) {
                    closeInvite()
                    if (isCurrent(payload)) discardInvite()
                }
            }) {
                body.addView(qr)
                body.addView(value)
                body.addView(remaining)
                body.addView(expired)
                body.addView(expiredNotice)
                body.addView(copyNotice)
                body.addView(feedback)
                body.addView(copyError)
                actions.addView(ui.button("Done") { requestDismiss() })
                actions.addView(copy)
            }
            activity.lifecycle.addObserver(resumeObserver)
        }

        private fun refresh() {
            handler.removeCallbacks(tick)
            val now = System.currentTimeMillis()
            val live = now < expiresAt
            qr.isVisible = live
            value.isVisible = live
            remaining.isVisible = live
            expired.isVisible = !live
            expiredNotice.isVisible = !live
            copy.isVisible = Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q
            ui.bindButton(copy, "Copy invitation", live) { copyInvitation() }
            copyNotice.isVisible = live && !copy.isVisible
            if (live) {
                remaining.setText(inviteExpiryLabel(expiresAt, now))
                handler.postDelayed(tick, minOf(1000L, expiresAt - now))
            } else {
                qr.setImageDrawable(null)
                value.text = ""
                feedback.isVisible = false
                copyError.isVisible = false
            }
        }

        override fun close() {
            activity.lifecycle.removeObserver(resumeObserver)
            handler.removeCallbacks(tick)
            qr.setImageDrawable(null)
            value.text = ""
            super.close()
        }
    }
}
