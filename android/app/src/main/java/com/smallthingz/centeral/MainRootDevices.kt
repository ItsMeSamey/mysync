package com.smallthingz.centeral

import android.view.View
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import android.widget.LinearLayout
import androidx.core.view.ViewCompat
import android.view.ViewGroup
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import com.smallthingz.centeral.nativeui.CenteralTextTone
import org.json.JSONObject
import smallthingz.ui.components.NativeGroupLayout
import smallthingz.ui.components.NativeScreenSpacing
import smallthingz.ui.components.NativeSettingsRow
import smallthingz.ui.icons.MaterialRoundedIcon
import smallthingz.ui.icons.MaterialRoundedIconDrawable
import smallthingz.ui.reverb.ReverbIcon
import smallthingz.ui.reverb.ReverbStandardIconButtonView
import smallthingz.ui.text.NativeTypographyRole
import kotlin.math.roundToInt

/** Reconcile direct children by identity. Live data and callback updates keep the same native widgets. */
internal open class MainPageActions(
    private val ui: CenteralNativeUi,
    private val column: ViewGroup,
    private val gapDp: Int,
    private val surface: NativeGroupLayout? = null,
) {
    private data class Slot(val key: Any, val occurrence: Int)
    private val views = mutableMapOf<Slot, View>()
    protected val groups = mutableMapOf<View, MainPageActions>()
    private val occurrences = mutableMapOf<Any, Int>()
    private val order = mutableListOf<View>()

    protected fun <R> reconcile(receiver: R, content: R.() -> Unit) {
        occurrences.clear()
        order.clear()
        receiver.content()
        val retained = order.toHashSet()
        views.entries.removeAll { (_, child) ->
            if (child in retained) return@removeAll false
            column.removeView(child)
            groups.remove(child)
            ui.release(child)
            true
        }
        order.forEachIndexed { index, child ->
            if (child.parent !== column) {
                if (surface != null) {
                    surface.addRow(index, child, NativeGroupLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT))
                } else {
                    column.addView(child, index, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT))
                }
            }
            if (surface != null) {
                val params = child.layoutParams as NativeGroupLayout.LayoutParams
                val divided = index > 0
                if (params.dividerTop != divided) {
                    params.dividerTop = divided
                    child.layoutParams = params
                }
            } else if (column is LinearLayout) {
                val params = child.layoutParams as LinearLayout.LayoutParams
                val margin = if (index == 0) 0 else (gapDp * column.resources.displayMetrics.density).toInt()
                if (params.topMargin != margin) {
                    params.topMargin = margin
                    child.layoutParams = params
                }
            }
        }
        var firstMove = order.indices.firstOrNull { column.getChildAt(it) !== order[it] } ?: return
        // An exposed column may contain caller-owned children. Keep their existing ordering
        // behavior; skip moves only when every direct child is a distinct tracked row.
        if (column.childCount == order.size && retained.size == order.size) {
            for (index in firstMove until column.childCount) {
                if (firstMove < order.size && column.getChildAt(index) === order[firstMove]) firstMove++
            }
        }
        // Keep the already ordered prefix in place and move only the remaining suffix.
        for (index in firstMove until order.size) {
            val child = order[index]
            if (column.getChildAt(column.childCount - 1) !== child) column.bringChildToFront(child)
        }
    }

    @Suppress("UNCHECKED_CAST")
    fun <V : View> widget(key: Any, create: () -> V): V {
        val occurrence = occurrences.getOrElse(key) { 0 }
        occurrences[key] = occurrence + 1
        val child = views.getOrPut(Slot(key, occurrence)) {
            create().apply {
                if (surface != null && this !is NativeSettingsRow) {
                    val density = resources.displayMetrics.density
                    val horizontal = (NativeScreenSpacing.SECTION_VERTICAL_DP * density).roundToInt()
                    val vertical = (NativeScreenSpacing.CONTROL_GAP_DP * density).roundToInt()
                    setPaddingRelative(horizontal, vertical, horizontal, vertical)
                }
            }
        } as V
        order.add(child)
        return child
    }


}

internal class MainPageRows(
    private val ui: CenteralNativeUi,
    val column: ViewGroup = ui.column(),
    gapDp: Int = 8,
    surface: NativeGroupLayout? = null,
) : MainPageActions(ui, column, gapDp, surface) {
    fun render(content: MainPageRows.() -> Unit) = reconcile(this, content)

    fun group(key: Any, gapDp: Int = 0, content: MainPageRows.() -> Unit): View {
        val card = widget(key) {
            val nested = MainPageRows(ui, gapDp = gapDp)
            nested.column.also { groups[it] = nested }
        }
        (groups.getValue(card) as MainPageRows).render(content)
        return card
    }

    fun label(
        key: String, value: String, role: NativeTypographyRole = NativeTypographyRole.BODY_SMALL,
        tone: CenteralTextTone = CenteralTextTone.MUTED, description: String? = null,
    ) = widget(key) { ui.text(value, role, tone) }.apply {
        setText(value)
        contentDescription = description
    }

    fun entry(
        key: String, name: String, detail: String?, icon: MaterialRoundedIcon,
        status: String? = null, enabled: Boolean = true,
        rowAction: (() -> Unit)? = null, actions: List<DashboardRowAction> = emptyList(),
    ) {
        val row = widget("entry:$key") { ui.dashboardRow() }
        row.bindEntry(name, detail, icon, status, enabled, rowAction, actions)
    }

}

internal data class DashboardRowAction(
    val icon: ReverbIcon, val description: String, val enabled: Boolean,
    val destructive: Boolean = false, val click: () -> Unit,
)

/** Shared settings row and shared 48dp icon actions; no custom responsive row geometry. */
internal class DashboardNativeRow(private val ui: CenteralNativeUi) :
    NativeSettingsRow(ui.context, ui.environment.palette.settingsControls) {
    private val buttons = ui.row(gapDp = 0)
    private var icon: MaterialRoundedIconDrawable? = null
    private var boundActions = emptyList<DashboardRowAction>()
    private var boundLabel: Triple<String, String?, MaterialRoundedIcon>? = null
    private var boundRowAction: (() -> Unit)? = null
    private var clickableEntry = false

    fun bindEntry(name: String, detail: String?, glyph: MaterialRoundedIcon, status: String?,
                  enabled: Boolean, rowAction: (() -> Unit)?, actions: List<DashboardRowAction>) {
        val palette = ui.environment.palette
        if (icon?.icon != glyph) icon = MaterialRoundedIconDrawable(glyph,
            resources.displayMetrics.density, palette.ink)
        boundRowAction = rowAction
        val label = Triple(name, detail, glyph)
        val clickable = rowAction != null
        if (boundLabel != label || clickableEntry != clickable) {
            boundLabel = label
            clickableEntry = clickable
            bind(name, detail, icon, onClick = if (clickable) ({ boundRowAction?.invoke(); Unit }) else null)
        }
        // A disabled destructive action must not dim the still-readable item itself.
        isEnabled = rowAction == null || enabled
        val stateOwner = if (rowAction != null) this else titleView
        if (ViewCompat.getStateDescription(stateOwner) != status) ViewCompat.setStateDescription(stateOwner, status)
        if (titleView.tooltipText != status) titleView.tooltipText = status
        while (buttons.childCount > actions.size) buttons.removeViewAt(buttons.childCount - 1)
        while (buttons.childCount < actions.size) buttons.addView(
            ReverbStandardIconButtonView(context, ui.environment, inputRoot = { rootView }),
            LinearLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT))
        setAccessory(buttons.takeIf { actions.isNotEmpty() })
        boundActions = actions
        bindDashboardPalette()
    }

    fun bindDashboardPalette() {
        val environment = ui.environment
        val palette = environment.palette
        applyPalette(palette.settingsControls)
        boundActions.forEachIndexed { index, action ->
            val button = buttons.getChildAt(index) as ReverbStandardIconButtonView
            button.bind(environment, action.icon, action.description, action.enabled,
                when {
                    !action.enabled -> palette.muted
                    action.destructive -> palette.error
                    else -> palette.ink
                },
                palette.ink, action.click)
        }
    }
}

internal class MainRootDevices(private val ui: CenteralNativeUi) : AutoCloseable {
    private val surface = ui.group()
    private val rows = MainPageRows(ui, surface.pointerContent, surface = surface)
    val view = ui.column(sectionHeading(ui, "Devices"), surface)

    fun bind(snapshot: JSONObject, live: DeviceLiveStatusState, ready: Boolean,
        invite: () -> Unit, revoke: (String) -> Unit, respond: (String, Boolean) -> Unit,
        localNetwork: LocalNetworkDeviceAction? = null) {
        val devices = snapshot.array("devices").filterNot { it.optBoolean("revoked") }.sortedByDescending { it.optBoolean("current") }
        fun name(device: JSONObject) = deviceDisplayName(device.opt("name") as? String, device.optBoolean("current"))
        val counts = devices.groupingBy(::name).eachCount()
        rows.render {
            if (localNetwork?.missing == true) {
                entry("local-network", "Allow local network", null, MaterialRoundedIcon.Devices,
                    enabled = ready && !localNetwork.waiting, rowAction = localNetwork.enable)
            }
            entry("invite", "Invite device", null, MaterialRoundedIcon.Add,
                enabled = ready && localNetwork?.waiting != true, rowAction = invite)
            for (request in snapshot.array("device_pairing_requests")) {
                val id = request.optString("id")
                val title = deviceDisplayName(request.opt("device_name") as? String, false)
                entry("request:$id", title, devicePlatformLabel(request.optString("platform")),
                    MaterialRoundedIcon.Info, status = "Wants to join", actions = listOf(
                        DashboardRowAction(ReverbIcon.Close, "Decline $title", ready) { respond(id, false) },
                        DashboardRowAction(ReverbIcon.Check, "Approve $title", ready) { respond(id, true) },
                    ))
            }
            for (device in devices) {
                val id = device.optString("id")
                val current = device.optBoolean("current")
                val title = name(device)
                val account = snapshot.optString("local_public_key")
                val connected = if (current) "This device" else live.connectionStatus(account, id)
                val inventory = if (!current && connected != null) live.inventoryStatus(account, id) else null
                val status = listOfNotNull(connected, inventory?.description).joinToString(" · ").ifEmpty { null }
                val detail = listOfNotNull(devicePlatformLabel(device.optString("platform")),
                    id.takeLast(8).takeIf { counts.getValue(title) > 1 },
                    "Update MySync".takeIf { inventory == ResourceInventoryStatus.Incompatible }).joinToString(" · ")
                entry("device:$id", title, detail, when {
                    current -> MaterialRoundedIcon.CheckCircle
                    inventory == ResourceInventoryStatus.Incompatible -> MaterialRoundedIcon.Info
                    else -> MaterialRoundedIcon.Devices
                }, status = status ?: "Connection status unavailable",
                    actions = if (current) emptyList() else listOf(
                        DashboardRowAction(ReverbIcon.Delete, "Remove $title", ready, destructive = true) { revoke(id) }))
            }
        }
    }

    override fun close() = ui.release(view)
}

internal fun sectionHeading(ui: CenteralNativeUi, label: String) =
    ui.text(label, NativeTypographyRole.TITLE_MEDIUM).apply {
        ViewCompat.setAccessibilityHeading(this, true)
    }
