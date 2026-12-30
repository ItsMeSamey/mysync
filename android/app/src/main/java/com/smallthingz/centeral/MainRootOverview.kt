package com.smallthingz.centeral

import com.smallthingz.centeral.nativeui.CenteralNativeUi
import org.json.JSONObject
import smallthingz.ui.components.NativeScreenSpacing
import kotlin.math.roundToInt

/** One retained scroll body: devices and registered applications share the same account snapshot. */
internal class MainRootOverview(private val ui: CenteralNativeUi) : AutoCloseable {
    private val devices = MainRootDevices(ui)
    private val apps = MainRootSavedApps(ui)

    val view = ui.column(devices.view, apps.view,
        gapDp = NativeScreenSpacing.SECTION_VERTICAL_DP).apply {
        val density = resources.displayMetrics.density
        val horizontal = (NativeScreenSpacing.HORIZONTAL_DP * density).roundToInt()
        setPaddingRelative(horizontal, (NativeScreenSpacing.SECTION_VERTICAL_DP * density).roundToInt(),
            horizontal, (NativeScreenSpacing.BOTTOM_DP * density).roundToInt())
    }

    fun bind(snapshot: JSONObject, presentation: AppInventoryPresentation, live: DeviceLiveStatusState,
             deviceReady: Boolean, appsReady: Boolean, invite: () -> Unit,
             revoke: (String) -> Unit, respond: (String, Boolean) -> Unit, remove: (String) -> Unit,
             localNetwork: LocalNetworkDeviceAction? = null) {
        devices.bind(snapshot, live, deviceReady, invite, revoke, respond, localNetwork)
        apps.bind(presentation, appsReady, remove)
    }

    override fun close() {
        apps.clearBinding()
        ui.release(view)
    }
}
