package com.smallthingz.centeral

import android.app.Activity
import android.view.View
import smallthingz.ui.common.ControlTheme
import smallthingz.ui.components.NativePermissionDialog

/** One active decision per activity. Replace or close it before navigation. */
internal class Approval(private val activity: Activity) : AutoCloseable {
    private val theme by lazy { ControlTheme.resolve(activity) }
    private var dialog: NativePermissionDialog? = null

    fun show(title: String, summary: String, allow: String, choices: View? = null,
             cancel: () -> Unit = {}, accept: () -> Unit) {
        close()
        val decline = { close(); cancel() }
        dialog = NativePermissionDialog(activity, theme, activity.getDrawable(R.mipmap.ic_launcher),
            title, summary, "Cancel", allow, choices,
            onDeny = decline, onAllow = { close(); accept() }, onCancel = decline)
        dialog!!.show()
    }

    override fun close() {
        val current = dialog
        dialog = null
        current?.dismiss()
    }
}
