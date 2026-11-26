package com.smallthingz.centeral.sharedfolders

import android.view.View
import android.view.ViewTreeObserver
import com.smallthingz.centeral.livefolder.SafCopyColdFailure
import com.smallthingz.centeral.livefolder.SafCopyColdKind
import com.smallthingz.centeral.livefolder.SafCopyColdReason
import com.smallthingz.centeral.livefolder.SafCopyColdScope
import com.smallthingz.centeral.livefolder.SafCopyColdStage
import com.smallthingz.centeral.nativeui.CenteralNativeDialog
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import com.smallthingz.centeral.transfer.FilesTabInputEpoch
import smallthingz.ui.components.NativeMaterialButtonView

internal fun SharedFoldersColdIssue.description(): String {
    val diagnostic = diagnostic
    if (diagnostic != null) return when (diagnostic.failure) {
        SafCopyColdFailure.Missing -> if (diagnostic.scope in setOf(SafCopyColdScope.Inventory, SafCopyColdScope.Root))
            "Saved records were unavailable during the check" else "A saved record was missing during the check"
        SafCopyColdFailure.AccessDenied, SafCopyColdFailure.SecurityRefused -> "Access to saved records was denied"
        SafCopyColdFailure.Io -> when (diagnostic.stage) {
            SafCopyColdStage.RootAttributes, SafCopyColdStage.Enumeration -> "Saved records could not be listed"
            SafCopyColdStage.Startup -> "Saved records could not be checked"
            else -> "Saved record could not be read"
        }
        SafCopyColdFailure.UnsupportedOperation -> "Saved records could not be checked on this device"
        SafCopyColdFailure.UnsupportedSchema -> "Saved record format is not supported"
        SafCopyColdFailure.InvalidShape -> if (diagnostic.scope in setOf(SafCopyColdScope.Inventory, SafCopyColdScope.Root))
            "Saved records could not be checked" else "Saved record could not be interpreted"
        SafCopyColdFailure.InvalidJson,
        SafCopyColdFailure.InvalidSchema, SafCopyColdFailure.InvalidBinding -> "Saved record could not be interpreted"
        SafCopyColdFailure.Changed -> "Saved record changed while being checked"
        SafCopyColdFailure.Limit -> "Not all saved records could be checked"
        SafCopyColdFailure.Unexpected -> "Saved-record check could not finish"
    }
    return when (reason) {
        SafCopyColdReason.Unsettled -> "Cleanup is not confirmed"
        SafCopyColdReason.Malformed -> "Record could not be interpreted"
        SafCopyColdReason.Unreadable -> "Record could not be read"
        SafCopyColdReason.UncertainWrite -> "Record update is incomplete or uncertain"
        SafCopyColdReason.UnsupportedEntry -> "Record format is not supported"
        SafCopyColdReason.InventoryLimit -> "Not all records could be checked"
    }
}
internal fun SharedFoldersColdIssue.scopeLabel(): String = when (diagnostic?.scope) {
    SafCopyColdScope.Inventory, SafCopyColdScope.Root -> "Saved-record check"
    else -> when (kind) { SafCopyColdKind.Requester -> "Browsing"; SafCopyColdKind.Copy -> "Copy attempt" }
}

/** Available even when no original live session can supply a SharedFoldersHostBinding. */
internal class SharedFoldersColdRecoveryNotice(
    private val ui: CenteralNativeUi, private val recovery: SharedFoldersColdRecovery,
    prominent: Boolean = true, private val inputEpoch: FilesTabInputEpoch? = null,
) {
    private var dialog: CenteralNativeDialog? = null
    val view: NativeMaterialButtonView = ui.button(label(prominent)) { open() }
    private var prominent = prominent
    private var pendingEpoch: Any? = null
    private fun restoreFocus() {
        val expected = pendingEpoch ?: return
        view.postOnAnimation {
            if (pendingEpoch !== expected) return@postOnAnimation
            if (view.hasWindowFocus()) {
                pendingEpoch = null
                if (view.isAttachedToWindow && view.isShown && !view.isInTouchMode &&
                    inputEpoch?.current === expected) view.requestFocus()
            }
        }
    }
    private val windowFocus = ViewTreeObserver.OnWindowFocusChangeListener { focused -> if (focused) restoreFocus() }
    private fun label(prominent: Boolean): String {
        val title = if (prominent) "Shared-folder copies need attention" else "Shared folders · New copies paused"
        return "$title\nView recovery details"
    }

    fun setProminent(value: Boolean) {
        if (prominent == value) return
        prominent = value
        ui.bindButton(view, label(value), true, ::open)
    }

    private fun open() {
        if (view.isAttachedToWindow && view.isShown && dialog == null) {
            pendingEpoch = null
            val keyboard = view.isFocused && view.hasWindowFocus() && !view.isInTouchMode
            dialog = ui.dialog("Shared folders status", onDismiss = {
                dialog = null
                pendingEpoch = if (keyboard && !view.isInTouchMode) inputEpoch?.current else null
                restoreFocus()
            }) {
                val paragraphs = buildList {
                    add(ui.text("Browsing shared folders and starting new copies are paused."))
                    add(ui.text(if (recovery.inventoryFailed) "Some saved records could not be checked." else "Unfinished records were found."))
                    recovery.issues.forEach { issue ->
                        val count = if (issue.count == 1) "1 reported issue" else "${issue.count} reported issues"
                        add(ui.text("${issue.scopeLabel()} · $count · ${issue.description()}"))
                    }
                    add(ui.text("Folder sync and Send files show their own status."))
                    add(ui.text("Cleanup and retry are unavailable here. Reviewing these details leaves saved records unchanged."))
                }
                body.addView(ui.column(*paragraphs.toTypedArray(), gapDp = 12))
                actions.addView(ui.button("Close") { requestDismiss() })
            }
        }
    }
    init {
        view.addOnAttachStateChangeListener(object : View.OnAttachStateChangeListener {
            override fun onViewAttachedToWindow(view: View) {
                view.viewTreeObserver.addOnWindowFocusChangeListener(windowFocus)
            }
            override fun onViewDetachedFromWindow(view: View) {
                pendingEpoch = null
                if (view.viewTreeObserver.isAlive) view.viewTreeObserver.removeOnWindowFocusChangeListener(windowFocus)
                dialog?.close()
                dialog = null
            }
        })
    }
}
