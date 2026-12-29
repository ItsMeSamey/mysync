package com.smallthingz.centeral

import android.widget.LinearLayout
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import org.json.JSONObject
import smallthingz.ui.components.NativeScreenSpacing
import kotlin.math.roundToInt

/** One retained scroll body: devices and registered applications share the same account snapshot. */
internal class MainRootOverview(private val ui: CenteralNativeUi) : AutoCloseable {
    private val devices = MainRootDevices(ui)
    private val apps = MainRootSavedApps(ui)

    private fun section(content: LinearLayout) = ui.group(content.apply {
        val inset = (NativeScreenSpacing.SECTION_VERTICAL_DP * resources.displayMetrics.density).roundToInt()
        setPaddingRelative(inset, inset, inset, inset)
    })

    val view = ui.column(section(devices.view), section(apps.view),
        gapDp = NativeScreenSpacing.SECTION_VERTICAL_DP).apply {
        val density = resources.displayMetrics.density
        val horizontal = (NativeScreenSpacing.HORIZONTAL_DP * density).roundToInt()
        setPaddingRelative(horizontal, (NativeScreenSpacing.SECTION_VERTICAL_DP * density).roundToInt(),
            horizontal, (NativeScreenSpacing.BOTTOM_DP * density).roundToInt())
    }

    fun bind(snapshot: JSONObject, live: DeviceLiveStatusState,
             deviceReady: Boolean, appsReady: Boolean, invite: () -> Unit,
             revoke: (String) -> Unit, respond: (String, Boolean) -> Unit, remove: (String) -> Unit) {
        devices.bind(snapshot, live, deviceReady, invite, revoke, respond)
        apps.bind(snapshot, appsReady, remove)
    }

    override fun close() = ui.release(view)
}
