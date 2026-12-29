package com.smallthingz.centeral

import android.content.Context
import android.view.View
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import android.widget.LinearLayout
import androidx.core.view.ViewCompat
import android.view.Gravity
import android.view.ViewGroup
import com.smallthingz.centeral.nativeui.CenteralButtonTier
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import com.smallthingz.centeral.nativeui.CenteralTextTone
import org.json.JSONObject
import smallthingz.ui.components.NativeGroupLayout
import smallthingz.ui.components.NativeScreenSpacing
import smallthingz.ui.text.NativeTypographyRole
import kotlin.math.roundToInt

/** Let actions wrap into a column when their translated or scaled labels need more width. */
private class MainPageActionRow(context: Context, private val minimumCellDp: Int, private val compactTrailing: Boolean) : LinearLayout(context) {
    init { gravity = Gravity.CENTER_VERTICAL }

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        val density = resources.displayMetrics.density
        val gap = (8 * density).toInt()
        val cell = minimumCellDp * density * resources.configuration.fontScale.coerceAtLeast(1f)
        val available = MeasureSpec.getSize(widthMeasureSpec) - paddingLeft - paddingRight
        val wide = available >= childCount * cell + (childCount - 1) * gap
        orientation = if (wide) HORIZONTAL else VERTICAL
        for (index in 0 until childCount) {
            val params = getChildAt(index).layoutParams as LayoutParams
            params.width = when {
                wide && compactTrailing && index == 1 -> cell.roundToInt()
                wide -> 0
                else -> MATCH_PARENT
            }
            params.height = WRAP_CONTENT
            params.weight = if (wide && !(compactTrailing && index == 1)) 1f else 0f
            params.marginStart = if (wide && index > 0) gap else 0
            params.topMargin = if (!wide && index > 0) gap else 0
            params.resolveLayoutDirection(layoutDirection)
        }
        super.onMeasure(widthMeasureSpec, heightMeasureSpec)
    }
}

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
            } else if (column is LinearLayout && column !is MainPageActionRow) {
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
                if (surface != null) {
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

    fun action(
        key: String,
        label: String,
        enabled: Boolean = true,
        tier: CenteralButtonTier = CenteralButtonTier.TEXT,
        description: String? = null,
        onClick: () -> Unit,
    ): View = widget(key) { ui.button(label, enabled, tier, onClick) }.apply {
        ui.bindButton(this, label, enabled, onClick)
        contentDescription = description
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

    fun actionRow(key: String, minimumCellDp: Int = 112, compactTrailing: Boolean = false, content: MainPageRows.() -> Unit) {
        val row = widget(key) {
            MainPageActionRow(column.context, minimumCellDp, compactTrailing).also { groups[it] = MainPageRows(ui, it) }
        }
        (groups.getValue(row) as MainPageRows).render(content)
    }

    fun label(
        key: String, value: String, role: NativeTypographyRole = NativeTypographyRole.BODY_SMALL,
        tone: CenteralTextTone = CenteralTextTone.MUTED, description: String? = null,
    ) = widget(key) { ui.text(value, role, tone) }.apply {
        setText(value)
        contentDescription = description
    }

    fun heading(key: String, value: String) =
        label(key, value, NativeTypographyRole.TITLE_MEDIUM, CenteralTextTone.DEFAULT).apply {
            ViewCompat.setAccessibilityHeading(this, true)
        }

    fun item(key: String, name: String, detail: String, enabled: Boolean,
             removeLabel: String = "Remove", removeDescription: String = "Remove $name",
             remove: (() -> Unit)? = null) {
        actionRow("item:$key", compactTrailing = true) {
            group("details") {
                label("name", name, NativeTypographyRole.TITLE_SMALL, CenteralTextTone.DEFAULT)
                if (detail.isNotBlank()) label("detail", detail)
            }
            if (remove != null) action("remove", removeLabel, enabled, CenteralButtonTier.ERROR_TEXT, removeDescription, remove)
        }
    }
}

internal class MainRootDevices(private val ui: CenteralNativeUi) : AutoCloseable {
    private val surface = ui.group()
    private val rows = MainPageRows(ui, surface.pointerContent, surface = surface)
    val view = ui.column(sectionHeading(ui, "Devices"), surface)

    fun bind(snapshot: JSONObject, live: DeviceLiveStatusState, ready: Boolean,
        invite: () -> Unit, revoke: (String) -> Unit, respond: (String, Boolean) -> Unit) {
        val devices = snapshot.array("devices").filterNot { it.optBoolean("revoked") }.sortedByDescending { it.optBoolean("current") }
        fun name(device: JSONObject) = deviceDisplayName(device.opt("name") as? String, device.optBoolean("current"))
        val counts = devices.groupingBy(::name).eachCount()
        rows.render {
            group("invite") {
                action("invite", "Invite device", ready, CenteralButtonTier.FILLED, onClick = invite)
            }
            for (request in snapshot.array("device_pairing_requests")) {
                val id = request.optString("id")
                val title = deviceDisplayName(request.opt("device_name") as? String, false)
                group("request:$id", NativeScreenSpacing.CONTROL_GAP_DP) {
                    item("details", title, devicePlatformLabel(request.optString("platform")) + " · Wants to join", ready)
                    actionRow("respond") {
                        action("decline", "Decline", ready, description = "Decline $title") { respond(id, false) }
                        action("approve", "Approve", ready, CenteralButtonTier.OUTLINED, "Approve $title") { respond(id, true) }
                    }
                }
            }
            for (device in devices) {
                val id = device.optString("id")
                val current = device.optBoolean("current")
                val title = name(device)
                val status = if (current) "This device" else live.connectionStatus(snapshot.optString("local_public_key"), id)
                val detail = listOfNotNull(devicePlatformLabel(device.optString("platform")),
                    id.takeLast(8).takeIf { counts.getValue(title) > 1 }, status).joinToString(" · ")
                item("device:$id", title, detail, ready, remove = if (current) null else ({ revoke(id) }))
            }
        }
    }

    override fun close() = ui.release(view)
}

internal fun sectionHeading(ui: CenteralNativeUi, label: String) =
    ui.text(label, NativeTypographyRole.TITLE_MEDIUM).apply {
        ViewCompat.setAccessibilityHeading(this, true)
    }
