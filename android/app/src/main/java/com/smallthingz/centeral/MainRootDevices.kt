package com.smallthingz.centeral

import android.content.Context
import android.graphics.Rect
import android.graphics.Typeface
import android.os.Bundle
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.view.ViewTreeObserver
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import android.widget.LinearLayout
import androidx.activity.ComponentActivity
import androidx.core.view.ViewCompat
import androidx.core.view.doOnPreDraw
import com.smallthingz.centeral.nativeui.CenteralButtonTier
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import com.smallthingz.centeral.nativeui.CenteralTextTone
import com.smallthingz.centeral.network.CenteralVpnController
import com.smallthingz.centeral.network.VpnStatus
import org.json.JSONObject
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.components.NativeLabeledTextField
import smallthingz.ui.gallery.GalleryActionRow
import smallthingz.ui.text.NativeTypographyRole
import kotlin.math.roundToInt

private class DeviceLiveMarker(private val ui: CenteralNativeUi) : android.graphics.drawable.Drawable() {
    private val paint = android.graphics.Paint(android.graphics.Paint.ANTI_ALIAS_FLAG)
    override fun draw(canvas: android.graphics.Canvas) {
        val density = ui.context.resources.displayMetrics.density
        paint.color = ui.environment.palette.primary
        val x = if (layoutDirection == View.LAYOUT_DIRECTION_RTL) bounds.right - 3 * density else bounds.left + 3 * density
        canvas.drawCircle(x, bounds.top + 8 * density * ui.context.resources.configuration.fontScale, 3 * density, paint)
    }
    override fun setAlpha(alpha: Int) { paint.alpha = alpha }
    override fun setColorFilter(filter: android.graphics.ColorFilter?) { paint.colorFilter = filter }
    @Deprecated("Deprecated in Java")
    override fun getOpacity() = android.graphics.PixelFormat.TRANSLUCENT
}

private class PageFocusOutline(
    private val view: View, private val ui: CenteralNativeUi, private val capsule: Boolean,
) : android.graphics.drawable.Drawable() {
    private val density = view.resources.displayMetrics.density
    private val paint = android.graphics.Paint(android.graphics.Paint.ANTI_ALIAS_FLAG).apply {
        style = android.graphics.Paint.Style.STROKE
        strokeWidth = 2 * density
    }
    override fun draw(canvas: android.graphics.Canvas) {
        if (!view.isFocused || (capsule && view.isInTouchMode)) return
        paint.color = if (capsule) ui.environment.palette.onSurface else ui.environment.palette.primary
        val radius = if (capsule) bounds.height() / 2f else 8 * density
        canvas.drawRoundRect(bounds.left + density, bounds.top + density, bounds.right - density,
            bounds.bottom - density, radius, radius, paint)
    }
    override fun isStateful() = true
    override fun onStateChange(state: IntArray): Boolean {
        invalidateSelf()
        return true
    }
    override fun setAlpha(alpha: Int) { paint.alpha = alpha }
    override fun setColorFilter(filter: android.graphics.ColorFilter?) { paint.colorFilter = filter }
    @Deprecated("Deprecated in Java")
    override fun getOpacity() = android.graphics.PixelFormat.TRANSLUCENT
}

/** Let actions wrap into a column when their translated or scaled labels need more width. */
private class MainPageActionRow(context: Context, private val minimumCellDp: Int, private val compactTrailing: Boolean) : LinearLayout(context) {
    init { gravity = Gravity.CENTER_VERTICAL }

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        val density = resources.displayMetrics.density
        val gap = (8 * density).toInt()
        val cell = minimumCellDp * density * resources.configuration.fontScale.coerceAtLeast(1f)
        val available = MeasureSpec.getSize(widthMeasureSpec) - paddingLeft - paddingRight
        val wide = compactTrailing || available >= childCount * cell + (childCount - 1) * gap
        orientation = if (wide) HORIZONTAL else VERTICAL
        for (index in 0 until childCount) {
            val params = getChildAt(index).layoutParams as LayoutParams
            params.width = when {
                compactTrailing && index == 1 -> (48 * density).roundToInt()
                wide -> 0
                else -> MATCH_PARENT
            }
            params.height = if (compactTrailing && index == 1) (48 * density).roundToInt() else WRAP_CONTENT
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
                val params = if (column is GalleryActionRow) ViewGroup.MarginLayoutParams(WRAP_CONTENT, WRAP_CONTENT)
                    else LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT)
                column.addView(child, index, params)
            }
            if (column is LinearLayout && column !is MainPageActionRow) {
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
        val child = views.getOrPut(Slot(key, occurrence), create) as V
        order.add(child)
        return child
    }

    fun action(
        key: String,
        label: String,
        enabled: Boolean = true,
        tier: CenteralButtonTier = CenteralButtonTier.TEXT,
        description: String? = null,
        expanded: Boolean? = null,
        onClick: () -> Unit,
    ): View = widget(key) { ui.button(label, enabled, tier, onClick) }.apply {
        ui.bindButton(this, label, enabled, onClick)
        contentDescription = description
        ViewCompat.setStateDescription(this, expanded?.let { if (it) "Expanded" else "Collapsed" })
    }

    fun renderActions(content: MainPageActions.() -> Unit) = reconcile(this, content)
}

internal class MainPageRows(
    private val ui: CenteralNativeUi,
    val column: LinearLayout = ui.column(),
    gapDp: Int = 8,
) : MainPageActions(ui, column, gapDp) {
    fun render(content: MainPageRows.() -> Unit) = reconcile(this, content)

    fun group(key: Any, content: MainPageRows.() -> Unit): View {
        val card = widget(key) {
            val nested = MainPageRows(ui, gapDp = 4)
            val padding = (12 * column.resources.displayMetrics.density).toInt()
            nested.column.setPadding(padding, padding, padding, padding)
            ui.group(nested.column).also { groups[it] = nested }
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

    fun flowActions(key: String, content: MainPageActions.() -> Unit) {
        val row = widget(key) {
            GalleryActionRow(column.context, gapDp = 8f, verticalGapDp = 4f).also {
                groups[it] = MainPageActions(ui, it, 0)
            }
        }
        groups.getValue(row).renderActions(content)
    }

    fun label(
        key: String, value: String, role: NativeTypographyRole = NativeTypographyRole.BODY_SMALL,
        tone: CenteralTextTone = CenteralTextTone.MUTED, description: String? = null,
    ) = widget(key) { ui.text(value, role, tone) }.apply {
        setText(value)
        contentDescription = description
    }

    fun heading(key: String, value: String, role: NativeTypographyRole = NativeTypographyRole.TITLE_SMALL) {
        ViewCompat.setAccessibilityHeading(label(key, value, role, CenteralTextTone.DEFAULT), true)
    }

    fun selectedText(key: String, value: String, monospace: Boolean = true, showFocusOutline: Boolean = false) {
        widget(key) {
            ui.selectableText(value).apply {
                if (monospace) typeface = Typeface.MONOSPACE
                if (showFocusOutline) {
                    val density = resources.displayMetrics.density
                    val inset = (6 * density).roundToInt()
                    setPadding(inset, inset, inset, inset)
                    defaultFocusHighlightEnabled = false
                    foreground = PageFocusOutline(this, ui, capsule = false)
                }
            }
        }.apply { if (text.toString() != value) text = value }
    }

    fun identity(label: String, id: String, expanded: Boolean, onToggle: () -> Unit) {
        if (expanded) {
            label("identityLabel", label, NativeTypographyRole.LABEL_SMALL)
            selectedText("identityValue", id)
        }
        action("identityToggle", if (expanded) "Hide identity" else "Identity details",
            expanded = expanded, onClick = onToggle)
    }
}

internal class MainRootDevices(
    private val activity: ComponentActivity,
    private val ui: CenteralNativeUi,
    savedState: Bundle? = null,
) : AutoCloseable {
    private val rows = MainPageRows(ui)
    val view: View get() = rows.column
    private var pendingState = savedState
    private var owner: BuiltInTunnelBinding? = null
    private var displayedAccount: String? = null
    private var model: DeviceMeshModel? = null
    private val expanded = mutableSetOf<String>()
    private val hostnames = mutableMapOf<String, InstalledOverviewRoute>()
    private val hiddenRequests = mutableSetOf<String>()
    private var renameFocusId: String? = null
    private var renameFocusVersion = 0L
    private var revealSendId: String? = null
    private var searchField: NativeLabeledTextField? = null
    private var restoreSearch: Pair<Int, Int>? = null
    private var lastSearchReveal: List<Any?>? = null
    private var statusView: DeviceMeshStatusCard? = null
    private var statusDeferred = false
    private var closed = false
    private var renderPage: (() -> Unit)? = null

    private val renameFocusChanged = ViewTreeObserver.OnGlobalFocusChangeListener { _, focused ->
        if (!closed && focused != null && activity.window.decorView.hasWindowFocus()) {
            // A newer page focus choice retires both unbound and already posted returns.
            renameFocusId = null
            renameFocusVersion++
        }
    }

    init {
        activity.window.decorView.viewTreeObserver.addOnGlobalFocusChangeListener(renameFocusChanged)
    }

    fun bind(
        snapshot: JSONObject,
        deviceMesh: DeviceMeshModel,
        meshBinding: BuiltInTunnelBinding,
        liveStatus: DeviceLiveStatusState,
        search: String,
        onSearchChange: (String) -> Unit,
        mutationsEnabled: Boolean,
        responsesEnabled: Boolean,
        inventoryCurrent: Boolean,
        renameDeviceId: String?,
        onNavigate: (MobileTab) -> Unit,
        onSendFiles: (String) -> Unit,
        onAddDevice: () -> Unit,
        onRenameDevice: (String) -> Unit,
        onRevokeDevice: (String) -> Unit,
        onRespondDevicePairing: (String, Boolean) -> Unit,
        meshState: DeviceMeshUiState = deviceMesh.state.value,
        nativeMesh: VpnStatus? = deviceMeshOutcome(meshState, CenteralVpnController.status.value),
    ) {
        if (closed) return
        val account = snapshot.optString("local_public_key")
        if (owner != meshBinding || model !== deviceMesh || displayedAccount != account) {
            rows.render {}
            expanded.clear()
            hostnames.clear()
            hiddenRequests.clear()
            renameFocusId = null
            revealSendId = null
            restoreSearch = null
            statusView = null
            lastSearchReveal = null
            owner = meshBinding
            model = deviceMesh
            displayedAccount = account
            pendingState?.takeIf {
                it.getString("account") == meshBinding.accountId && it.getLong("generation") == meshBinding.accountGeneration &&
                    it.getString("displayed") == account
            }?.let { state ->
                state.getStringArrayList("expanded")?.let(expanded::addAll)
                state.getStringArrayList("hiddenRequests")?.let(hiddenRequests::addAll)
                state.getBundle("hostnames")?.let { saved ->
                    for (id in saved.keySet()) {
                        val route = saved.getStringArrayList(id) ?: continue
                        if (route.size == 2) hostnames[id] = InstalledOverviewRoute(route[0], route[1])
                    }
                }
                renameFocusId = state.getString("renameFocusId")
                if (state.getBoolean("searchFocused")) {
                    restoreSearch = state.getInt("searchStart") to state.getInt("searchEnd")
                }
            }
            pendingState = null
        }

        val devices = snapshot.array("devices").filterNot { it.optBoolean("revoked") }
            .sortedByDescending { it.optBoolean("current") }
        val names = devices.groupingBy { deviceDisplayName(it.opt("name") as? String, it.optBoolean("current")) }.eachCount()
        val query = search.trim()
        val routes = installedOverviewRoutes(snapshot, meshBinding, inventoryCurrent, meshState, nativeMesh)
        val visible = devices.filter { overviewDeviceMatchesSearch(it, query, routes) }
        val single = inventoryCurrent && devices.singleOrNull()?.optBoolean("current") == true
        val guidance = single && visible.any { it.optBoolean("current") }
        val defer = single && account.equals(meshBinding.accountId, true) &&
            meshState == DeviceMeshUiState(binding = meshBinding) && nativeMesh == null
        val requests = snapshot.array("device_pairing_requests")
        val incoming = snapshot.array("connection_requests").count { it.optBoolean("incoming") }
        val enabled = mutationsEnabled && responsesEnabled
        if (inventoryCurrent) {
            expanded.retainAll(devices.map { it.optString("id") }.toSet())
            hiddenRequests.retainAll(requests.map { it.optString("id") }.toSet())
            hostnames.entries.removeAll { (id, route) -> routes[id] != route }
        }
        if (renameDeviceId != null) renameFocusId = renameDeviceId
        if (defer != statusDeferred) {
            // Move only the status card; the focused search editor stays attached.
            statusView?.let { rows.column.removeView(it) }
            statusDeferred = defer
        }

        fun MainPageRows.status() {
            statusView = widget("meshStatus") { DeviceMeshStatusCard(ui, deviceMesh) }.also { it.bind(meshState, nativeMesh) }
        }

        renderPage = {
            rows.render {
                actionRow("toolbar", minimumCellDp = 128) {
                    heading("heading", "Your devices", NativeTypographyRole.TITLE_LARGE)
                    action("add", "Add device", mutationsEnabled, CenteralButtonTier.FILLED, onClick = onAddDevice)
                }
                if (!defer) status()
                liveStatus.sectionStatus?.let { label("liveStatus", it, NativeTypographyRole.LABEL_MEDIUM) }
                val field = widget("search") {
                    ui.field("Search devices", search, onSearchChange).apply {
                        editor.setSingleLine(true)
                        editor.setOnFocusChangeListener { _, focused -> if (focused) revealSearch(this) }
                    }
                }
                searchField = field
                ui.bindField(field, search, onSearchChange)
                field.setPlaceholder(if (routes.isEmpty()) "Name, platform or ID" else "Name, ID or address")
                val clear = field.trailingHost.getChildAt(0)
                if (search.isEmpty()) {
                    if (clear != null) {
                        field.setTrailingContent(null)
                        ui.release(clear)
                    }
                } else {
                    val clearSearch = {
                        field.editor.requestFocus()
                        onSearchChange("")
                    }
                    if (clear == null) {
                        field.setTrailingContent(ui.button("Clear", tier = CenteralButtonTier.TEXT, onClick = clearSearch)
                            .apply {
                                contentDescription = "Clear device search"
                                val target = (48 * resources.displayMetrics.density).roundToInt()
                                val width = maxOf(target, preferredWidth(false))
                                layoutParams = android.widget.FrameLayout.LayoutParams(width, maxOf(target, intrinsicHeight(width)))
                                defaultFocusHighlightEnabled = false
                                foreground = PageFocusOutline(this, ui, capsule = true)
                            })
                    } else {
                        ui.bindButton(clear as NativeMaterialButtonView, "Clear", onClick = clearSearch)
                    }
                }
                if (guidance) label("guidance", "Add another device to share files and app settings between your devices.")
                if (query.isNotEmpty()) {
                    val total = if (devices.size == 1) "1 device" else "${devices.size} devices"
                    label("count", "${visible.size} of $total", NativeTypographyRole.LABEL_MEDIUM)
                    if (visible.isEmpty()) label("noMatch",
                        if (routes.isEmpty()) "No matching devices. Try a different name, platform or device ID."
                        else "No matching devices. Try a different name, device ID or address.",
                        NativeTypographyRole.BODY_MEDIUM, CenteralTextTone.DEFAULT)
                }
                if (devices.isEmpty()) group("empty") {
                    heading("title", "No linked devices")
                    label("subtitle", "Add a device to this account to get started.")
                }
                for (device in visible) {
                    val id = device.optString("id")
                    val current = device.optBoolean("current")
                    val name = deviceDisplayName(device.opt("name") as? String, current)
                    val platform = devicePlatformLabel(device.optString("platform"))
                    val hint = names.getValue(name) > 1 || name == "Unnamed device"
                    val live = liveStatus.connectionStatus(account, id)
                    val status = if (current) "This device" else live ?: "Linked"
                    val subtitle = listOf(platform, status, if (hint) "ID " + id.take(12) + "…" else "")
                        .filter(String::isNotBlank).joinToString(" · ")
                    val open = id in expanded
                    val condensed = !current && live != null && !open && !hint && platform.isNotBlank()
                    val route = routes[id]
                    group("device:$id") {
                        if (!current) widget("select") { DeviceMeshSelectionToggle(ui, deviceMesh, id, name, enabled) }
                            .bind(name, enabled)
                        actionRow("titleRow", compactTrailing = true) {
                            val title = label("name", name, NativeTypographyRole.TITLE_SMALL, CenteralTextTone.DEFAULT)
                            if (!current && live != null) {
                                if (title.foreground == null) title.foreground = DeviceLiveMarker(ui)
                            } else title.foreground = null
                            val gutter = if (!current && live != null) (8 * column.resources.displayMetrics.density).toInt() else 0
                            title.setPaddingRelative(gutter, 0, 0, 0)
                            action("disclose", if (open) "▴" else "▾", description = "Details for $name", expanded = open) {
                                if (open) {
                                    expanded.remove(id)
                                    hostnames.remove(id)
                                } else {
                                    expanded.add(id)
                                    if (!current) revealSendId = id
                                }
                                renderPage?.invoke()
                            }
                        }
                        val gutter = if (!current && live != null) (8 * column.resources.displayMetrics.density).toInt() else 0
                        label("status", if (condensed) status else subtitle, description = subtitle.takeIf { condensed })
                            .setPaddingRelative(gutter, 0, 0, 0)
                        if (!open && route != null) label("address", route.ipv4).setPaddingRelative(gutter, 0, 0, 0)
                        if (open) {
                            if (!current) {
                                val send = action("send", "Send files", enabled, CenteralButtonTier.OUTLINED) { onSendFiles(id) }
                                if (revealSendId == id) {
                                    revealSendId = null
                                    send.doOnPreDraw {
                                        if (send.isShown && id in expanded && !closed) {
                                            send.requestRectangleOnScreen(Rect(0, 0, send.width, send.height), true)
                                        }
                                    }
                                }
                            }
                            if (route != null) {
                                label("ipLabel", "IP address", NativeTypographyRole.LABEL_SMALL)
                                selectedText("ip", route.ipv4, false)
                                route.hostname?.let { hostname ->
                                    val shown = hostnames[id] == route
                                    action("showHost", if (shown) "Hide hostname" else "Show hostname", expanded = shown) {
                                        if (shown) hostnames.remove(id) else hostnames[id] = route
                                        renderPage?.invoke()
                                    }
                                    if (shown) {
                                        label("hostLabel", "Device hostname", NativeTypographyRole.LABEL_SMALL)
                                        selectedText("hostname", hostname, false)
                                    }
                                }
                            }
                            widget("divider") { ui.divider() }
                            val rename = action("rename", "Rename device", mutationsEnabled && inventoryCurrent, CenteralButtonTier.OUTLINED) {
                                onRenameDevice(id)
                            }
                            if (renameDeviceId == null && inventoryCurrent && renameFocusId == id) {
                                renameFocusId = null
                                val focusVersion = renameFocusVersion
                                rename.postOnAnimation {
                                    if (rename.isAttachedToWindow && rename.isShown && !closed &&
                                        renameFocusVersion == focusVersion) rename.requestFocus()
                                }
                            }
                            label("deviceIdLabel", "Device ID", NativeTypographyRole.LABEL_SMALL)
                            selectedText("deviceId", id)
                            if (!current) {
                                action("network", "Network access", enabled && meshState.canEditSelection, CenteralButtonTier.OUTLINED) {
                                    deviceMesh.openSubnet(id)
                                }
                                action("revoke", "Remove device", mutationsEnabled) { onRevokeDevice(id) }
                            }
                        }
                    }.tag = "device:$id"
                }
                if (defer) status()
                widget("meshActions") { DeviceMeshSelectionActions(ui, deviceMesh) }.bind(enabled, snapshot, devices.isNotEmpty() && !guidance)
                if (requests.isNotEmpty()) {
                    heading("requestTitle", "Device requests")
                    if (!responsesEnabled) label("updating", "Updating requests before another response.")
                }
                for (request in requests) {
                    val id = request.optString("id")
                    group("request:$id") {
                        heading("name", deviceDisplayName(request.opt("device_name") as? String, false))
                        label("platform", devicePlatformLabel(request.optString("platform")) + " · Wants to join your account")
                        identity("Request ID", id, id !in hiddenRequests) {
                            if (!hiddenRequests.remove(id)) hiddenRequests.add(id)
                            renderPage?.invoke()
                        }
                        actionRow("responses") {
                            action("decline", "Decline", responsesEnabled) { onRespondDevicePairing(id, false) }
                            action("approve", "Approve", responsesEnabled, CenteralButtonTier.FILLED) { onRespondDevicePairing(id, true) }
                        }
                    }
                }
                label("peopleHint", "Other accounts receive only the access you share.")
                action("people", when (incoming) {
                    0 -> "Manage people and access"
                    1 -> "Review 1 account request"
                    else -> "Review $incoming account requests"
                }) { onNavigate(MobileTab.People) }
            }
        }
        renderPage?.invoke()
        restoreSearch?.let { (start, end) ->
            restoreSearch = null
            val field = searchField
            field?.post {
                if (field.isAttachedToWindow && field.isShown && !closed && !activity.isFinishing && renameDeviceId == null) {
                    val editor = field.editor
                    if (editor.requestFocus()) {
                        val length = editor.length()
                        editor.setSelection(start.coerceIn(0, length), end.coerceIn(0, length))
                    }
                }
            }
        }
        val reveal = listOf(search, guidance, visible.isEmpty(), defer)
        if (reveal != lastSearchReveal) searchField?.let(::revealSearch)
        lastSearchReveal = reveal

        meshState.binding?.takeIf { account.equals(it.accountId, true) }?.let { binding ->
            val peers = devices.filterNot { it.optBoolean("current") }.map {
                MeshDeviceUi(it.optString("id"), deviceDisplayName(it.opt("name") as? String, false),
                    devicePlatformLabel(it.optString("platform")))
            }
            if (peers.sortedBy { it.id } != meshState.available) deviceMesh.updateDevices(binding, peers)
        }
    }

    private fun revealSearch(field: NativeLabeledTextField) {
        if (field.editor.hasFocus()) field.doOnPreDraw {
            if (field.isAttachedToWindow && field.editor.hasFocus() && !closed) {
                field.requestRectangleOnScreen(Rect(0, 0, field.width, field.height), true)
            }
        }
    }

    fun saveState(): Bundle = pendingState ?: Bundle().apply {
        putString("account", owner?.accountId)
        owner?.let { putLong("generation", it.accountGeneration) }
        putString("displayed", displayedAccount)
        putStringArrayList("expanded", ArrayList(expanded))
        putStringArrayList("hiddenRequests", ArrayList(hiddenRequests))
        putBundle("hostnames", Bundle().apply {
            for ((id, route) in hostnames) route.hostname?.let { putStringArrayList(id, arrayListOf(route.ipv4, it)) }
        })
        putString("renameFocusId", renameFocusId)
        searchField?.editor?.takeIf { it.hasFocus() }?.let { editor ->
            putBoolean("searchFocused", true)
            putInt("searchStart", editor.selectionStart)
            putInt("searchEnd", editor.selectionEnd)
        }
    }

    override fun close() {
        if (closed) return
        closed = true
        activity.window.decorView.viewTreeObserver.removeOnGlobalFocusChangeListener(renameFocusChanged)
        renderPage = null
        searchField = null
        statusView = null
        rows.render {}
        ui.release(view)
    }
}
