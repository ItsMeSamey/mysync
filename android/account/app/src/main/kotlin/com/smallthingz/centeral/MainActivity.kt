package com.smallthingz.centeral

import android.app.Activity
import android.content.Intent
import android.net.Uri
import android.provider.Settings
import android.window.OnBackInvokedCallback
import android.window.OnBackInvokedDispatcher
import android.content.pm.PackageManager.PERMISSION_GRANTED
import smallthingz.ui.text.NativeTypographyRole.*
import smallthingz.ui.text.NativeTypographyRole
import smallthingz.ui.text.view.ParagraphView
import smallthingz.ui.text.font.FontFamily
import android.os.*
import android.text.InputType
import android.view.*
import android.view.inputmethod.EditorInfo
import android.widget.LinearLayout
import android.widget.ScrollView
import org.json.JSONObject
import smallthingz.ui.components.*
import smallthingz.ui.icons.MaterialRoundedIcon
import smallthingz.ui.icons.MaterialRoundedIconDrawable
import smallthingz.ui.icons.NativeGlyphView
import smallthingz.ui.text.font.createFontFamilyResolver
import smallthingz.ui.unit.Density
import smallthingz.ui.dsl.child

open class MainActivity : Activity() {
    private val appearance = NativeUiAppearance.Default
    private val dark by lazy { NativeThemeMode.SYSTEM.isDark(resources.configuration) }
    private val colors by lazy { appearance.resolveColorScheme(this, dark) }
    private val fonts by lazy { createFontFamilyResolver(this) }
    private val density by lazy { Density(this) }
    private val approval = Approval(this)
    private val controls = mutableListOf<AutoCloseable>()
    private lateinit var content: LinearLayout
    private var waitingUntil = 0L
    private var inSettings = false
    private var returningFromSettings = false
    private val back = OnBackInvokedCallback {
        if (syncEnabled()) send() else finish()
    }
    private lateinit var page: LinearLayout
    private var generation = 0
    private var sensitive = false
    private var owner = ""
    private var afterPermission: (() -> Unit)? = null
    private fun dp(n: Int) = (n * resources.displayMetrics.density).toInt()

    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
        setRecentsScreenshotEnabled(false)
        page = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            clipChildren = false
            clipToPadding = false
            isForceDarkAllowed = false
            gravity = Gravity.CENTER
            isSaveFromParentEnabled = false
            addOnLayoutChangeListener { _, l, _, r, _, _, _, _, _ ->
                val pad = maxOf(dp(NativeScreenSpacing.HORIZONTAL_DP), (r-l-dp(420))/2)
                setPadding(pad,dp(NativeScreenSpacing.SECTION_VERTICAL_DP),pad,dp(NativeScreenSpacing.BOTTOM_DP))
            }
        }
        content = page
        setNativeContentView(ScrollView(this).apply {
            isFillViewport = true
            isVerticalScrollBarEnabled = false
            importantForAutofill = View.IMPORTANT_FOR_AUTOFILL_NO_EXCLUDE_DESCENDANTS
            importantForContentCapture = View.IMPORTANT_FOR_CONTENT_CAPTURE_NO_EXCLUDE_DESCENDANTS
            setOnApplyWindowInsetsListener { v, insets ->
                val p = insets.getInsets(WindowInsets.Type.systemBars() or
                    WindowInsets.Type.displayCutout() or WindowInsets.Type.ime())
                v.setPadding(p.left,p.top,p.right,p.bottom)
                insets
            }
            addView(page, -1, -2)
        }, colors, appearance)
        val bars = WindowInsetsController.APPEARANCE_LIGHT_STATUS_BARS or
            WindowInsetsController.APPEARANCE_LIGHT_NAVIGATION_BARS
        window.insetsController?.setSystemBarsAppearance(if (dark) 0 else bars, bars)
        if (hasAccount()) resumeAccount() else send()
    }

    override fun onResume() {
        super.onResume()
        if (returningFromSettings) {
            returningFromSettings = false
            if (syncEnabled() && localNetworkAllowed()) send() else settings(null)
        }
    }

    override fun onStop() {
        approval.close()
        if (sensitive) {
            clear()
            action("Back to account") { send() }
        }
        super.onStop()
    }
    override fun onDestroy() {
        clear()
        afterPermission = null
        super.onDestroy()
    }

    private fun clear(privateScreen: Boolean = false) {
        generation++
        approval.close()
        if (inSettings) onBackInvokedDispatcher.unregisterOnBackInvokedCallback(back)
        inSettings = false
        content = page
        page.gravity = Gravity.CENTER
        controls.forEach { it.close() }
        controls.clear()
        page.removeAllViews()
        sensitive = privateScreen
        if (privateScreen) window.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
        else window.clearFlags(WindowManager.LayoutParams.FLAG_SECURE)
        (page.parent as ScrollView).scrollTo(0,0)
    }

    private fun label(value: String, role: NativeTypographyRole = BODY_MEDIUM, mono: Boolean = false) {
        val style = appearance.typography[role]
        val ink = if (role == BODY_MEDIUM) colors.onSurfaceVariant else colors.onSurface
        val text = ParagraphView(this, if (mono) style.copy(fontFamily = FontFamily.Monospace) else style,
            density, fonts, ink)
        text.setText(value)
        text.isAccessibilityHeading = role == HEADLINE_MEDIUM || role == TITLE_LARGE
        content.addView(text, LinearLayout.LayoutParams(-2,-2).apply {
            gravity = Gravity.CENTER_HORIZONTAL
            topMargin = dp(if (role == TITLE_LARGE) NativeScreenSpacing.SECTION_VERTICAL_DP else 4)
            bottomMargin = dp(4)
        })
    }

    private fun icon(row: LinearLayout, symbol: MaterialRoundedIcon, label: String, click: () -> Unit): NativeGlyphView<MaterialRoundedIcon> {
        val glyph = NativeGlyphView(this, symbol, colors.onSurface, ::MaterialRoundedIconDrawable)
        val button = NativeStandardIconButtonView(this, density.density, colors.onSurface, glyph,
            { window, node -> glyph.bindDescriptionAccessibility(window, { node(glyph) }, { !node(glyph).hidden }) },
            { page })
        button.filterTouchesWhenObscured = true
        button.bindAction(density.density, label, true, colors.onSurface, click)
        row.addView(button, dp(48), dp(48))
        return glyph
    }

    private fun action(value: String, primary: Boolean = false, click: () -> Unit) {
        val recipe = if (primary) appearance.buttons.filled else appearance.buttons.neutralText
        val button = NativeMaterialButtonView(this, recipe, density, fonts, onClick = click).apply {
            filterTouchesWhenObscured = true
            bind(value, true, colors.buttonPalette)
        }
        controls.add(button)
        content.addView(NativeButtonTouchTarget(button), -1, -2)
    }

    private fun field(prompt: String, initial: String = "", secret: Boolean = false): NativeTextField {
        val row = content.child(LinearLayout(this), LinearLayout.LayoutParams(-1,-2).apply {
            bottomMargin = dp(NativeScreenSpacing.CONTROL_GAP_DP)
        }) { gravity = Gravity.CENTER_VERTICAL }
        val field = row.child(appearance.compactField.createField(this, colors), LinearLayout.LayoutParams(0,-2,1f)) {
            hint = prompt
            setSingleLine()
            isSaveEnabled = false
            filterTouchesWhenObscured = true
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS or
                (if (secret) InputType.TYPE_TEXT_VARIATION_PASSWORD else 0)
            imeOptions = EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING
            setText(initial)
        }
        if (secret) {
            val mask = field.transformationMethod
            lateinit var eye: NativeGlyphView<MaterialRoundedIcon>
            eye = icon(row, MaterialRoundedIcon.Visibility, "Show invite code") {
                val cursor = field.selectionEnd
                val show = field.transformationMethod === mask
                field.transformationMethod = if (show) null else mask
                field.setSelection(cursor.coerceAtLeast(0))
                eye.contentDescription = if (show) "Hide invite code" else "Show invite code"
                eye.bindGlyph(if (show) MaterialRoundedIcon.VisibilityOff else MaterialRoundedIcon.Visibility, colors.onSurface)
            }
        }
        return field
    }

    private fun network(start: () -> Unit) {
        if (localNetworkAllowed()) start()
        else {
            afterPermission = start
            requestPermissions(arrayOf(NETWORK_PERMISSION), 1)
        }
    }

    override fun onRequestPermissionsResult(code: Int, permissions: Array<out String>, results: IntArray) {
        super.onRequestPermissionsResult(code, permissions, results)
        if (code == 2) {
            settings(lastState)
            return
        }
        val start = afterPermission
        afterPermission = null
        if (code == 1 && results.firstOrNull() == PERMISSION_GRANTED) start?.invoke()
        else if (hasAccount()) settings(null) else errorPage("Allow local network access to join.")
    }

    private fun errorPage(message: String) {
        clear()
        label(message)
        action("Retry",true) { waitingUntil = 0L; send() }
        if (hasAccount()) action("Settings") { settings(null) }
    }

    private fun send(op: String = "status", id: String = "", name: String = "", code: String = "") {
        val request = JSONObject().put("op",op).put("owner",owner).put("id",id).put("name",name).put("code",code)
        clear(op == "invite")
        val ticket = generation
        page.addView(nativeActionSpinner(this, colors.primary), dp(32), dp(32))
        if (op == "join") label("Approve this device on the other device.")
        val app = applicationContext
        Thread {
            val reply = runCatching { app.account(request) }.getOrNull()
            runOnUiThread {
                if (ticket != generation || isFinishing) return@runOnUiThread
                when {
                    reply == null -> errorPage("Could not reach Centeral. Refresh to check the result.")
                    reply.has("error") -> errorPage(reply.optString("error"))
                    op == "status" -> show(reply)
                    op == "invite" -> invite(reply)
                    op == "create" || op == "join" -> resumeAccount()
                    else -> send()
                }
            }
        }.start()
    }

    private fun invite(reply: JSONObject) {
        clear(true)
        val ticket = generation
        label("Link a device", HEADLINE_MEDIUM)
        label("Use this code within 5 minutes.")
        label(reply.getString("code"), TITLE_LARGE, true)
        action("Check requests",true) { send() }
        page.postDelayed({ if (ticket == generation) send() },
            (reply.getLong("expires_ms")-System.currentTimeMillis()).coerceIn(0L,300000L))
    }

    private fun notice() = content.child(ParagraphView(this, appearance.typography[BODY_MEDIUM],
        density, fonts, colors.onSurfaceVariant), LinearLayout.LayoutParams(-1, -2)) {
        visibility = View.GONE
        accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
    }

    private fun ParagraphView.report(message: String, field: NativeTextField? = null) {
        visibility = View.VISIBLE
        setText(message)
        field?.requestFocus()
    }

    private fun join() {
        clear(true)
        label("Join account", HEADLINE_MEDIUM)
        val device = field("Device name", Build.MODEL)
        val secret = field("Invite code",secret=true)
        val warning = notice()
        action("Join",true) {
            val name = device.text.toString().trim()
            val code = secret.text.toString().trim()
            if (name.isEmpty()) warning.report("Enter a name", device)
            else if (code.isEmpty()) warning.report("Enter the code", secret)
            else { secret.text.clear(); send("join",name=name,code=code) }
        }
        action("Cancel") { secret.text.clear(); send() }
    }

    private fun notifyPeers(account: String, target: String) {
        clear()
        page.addView(nativeActionSpinner(this, colors.primary), dp(32), dp(32))
        val ticket = generation
        val app = applicationContext
        Thread {
            val result = runCatching {
                app.launch("passwords", "--notify", account, target).reply(byteArrayOf(), 25, 32)
            }.getOrNull()
            runOnUiThread {
                if (ticket != generation || isFinishing) return@runOnUiThread
                if (result == null) errorPage("Could not reach every device.") else send()
            }
        }.start()
    }

    private fun deviceName(item: JSONObject) {
        label("Device name", TITLE_MEDIUM)
        val edit = field("Name", item.getString("name"))
        val warning = notice()
        action("Save name") {
            val name = edit.text.toString().trim()
            if (name.isBlank()) warning.report("Enter a name", edit)
            else send("rename", item.getString("id"), name)
        }
    }

    private fun device(item: JSONObject, account: String) {
        val id = item.getString("id")
        val name = item.getString("name")
        val local = item.getBoolean("local")
        val row = NativeSettingsRow(this, colors.pageControls)
        row.filterTouchesWhenObscured = true
        val icon = MaterialRoundedIconDrawable(MaterialRoundedIcon.Devices, density.density, colors.onSurface)
        row.bind(name, if (local) "This device" else item.optString("platform"), icon) {
            clear()
            panel { deviceName(item) }
            if (!local) action("Notify device") { notifyPeers(account, id) }
            if (!local) action("Revoke access") {
                approval.show("Revoke access?", "$name keeps existing copies of your data.", "Revoke") {
                    send("revoke",id)
                }
            }
            action("Cancel") { send() }
        }
        content.addView(row, -1, -2)
    }

    private fun resumeAccount() {
        if (!syncEnabled()) { settings(null); return }
        if (waitingUntil == 0L) {
            network {
                if (!syncAllowed()) { settings(null); return@network }
                try {
                    startForegroundService(Intent(this, PeerService::class.java))
                    waitingUntil = SystemClock.elapsedRealtime() + 45_000
                    waitForAccount()
                } catch (_: Exception) { errorPage("Could not start sync.") }
            }
        } else if (SystemClock.elapsedRealtime() < waitingUntil) waitForAccount()
        else errorPage("Could not connect to Centeral.")
    }

    private fun waitForAccount() {
        clear()
        page.addView(nativeActionSpinner(this, colors.primary), dp(32), dp(32))
        val ticket = generation
        page.postDelayed({ if (ticket == generation) send() }, 750)
    }

    private fun panel(body: () -> Unit) {
        val group = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER_HORIZONTAL
            nativePanel(colors)
            val inset = dp(NativeScreenSpacing.CONTROL_GAP_DP)
            setPadding(inset, inset, inset, inset)
        }
        val shape = appearance.groupSurfaces.settingsGroup
        val surface = shape.create(this)
        shape.bindImmediately(surface, colors)
        surface.addRow(group)
        page.addView(surface, LinearLayout.LayoutParams(-1,-2).apply {
            topMargin = dp(NativeScreenSpacing.CONTROL_GAP_DP)
        })
        content = group
        try { body() } finally { content = page }
    }

    private var lastState: JSONObject? = null

    private fun settings(state: JSONObject?) {
        clear()
        waitingUntil = 0L
        lastState = state
        inSettings = true
        onBackInvokedDispatcher.registerOnBackInvokedCallback(OnBackInvokedDispatcher.PRIORITY_DEFAULT, back)
        page.gravity = Gravity.TOP or Gravity.CENTER_HORIZONTAL
        val header = page.child(LinearLayout(this), LinearLayout.LayoutParams(-1,-2)) {
            gravity = Gravity.CENTER_VERTICAL
        }
        icon(header, MaterialRoundedIcon.ArrowBack, "Back") { back.onBackInvoked() }
        val title = ParagraphView(this, appearance.typography[HEADLINE_SMALL], density, fonts, colors.onSurface)
        title.isAccessibilityHeading = true
        title.setText("Settings")
        header.addView(title, -2, -2)

        panel {
            val label = ParagraphView(this, appearance.typography[BODY_LARGE], density, fonts, colors.onSurface)
            label.setText("Automatic sync")
            val toggle = NativeToggleRow(this, label, null, NativeMaterialSwitchView(this, colors)) { enabled ->
                rememberSync(enabled)
                if (enabled) resumeAccount() else {
                    stopService(Intent(this, PeerService::class.java))
                    settings(null)
                }
            }
            toggle.filterTouchesWhenObscured = true
            toggle.bindToggle(syncEnabled(), true, colors)
            controls.add(toggle)
            content.addView(toggle, -1, -2)
        }

        val devices = state?.optJSONArray("devices")
        if (devices != null) {
            val local = (0 until devices.length()).map { devices.getJSONObject(it) }.firstOrNull { it.optBoolean("local") }
            if (local != null) panel { deviceName(local) }
        }

        label("Permissions", TITLE_LARGE)
        panel {
            if (Build.VERSION.SDK_INT >= 37) {
                permission("Local network", MaterialRoundedIcon.Devices, localNetworkAllowed()) {
                    network { if (syncEnabled()) send() else settings(null) }
                }
            }
            val alerts = android.Manifest.permission.POST_NOTIFICATIONS
            permission("Notifications", MaterialRoundedIcon.Info, checkSelfPermission(alerts) == PERMISSION_GRANTED) {
                requestPermissions(arrayOf(alerts), 2)
            }
            val warning = notice()
            action("App permissions") {
                openSettings(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, warning)
            }
            if (publicStorageEnabled()) action("All files access") {
                openSettings(Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION, warning)
            }
        }
        val account = state?.optString("account").orEmpty()
        if (account.isNotBlank()) panel {
            label("Account ID", TITLE_MEDIUM)
            label(account, BODY_MEDIUM, true)
            if (devices != null && devices.length() > 1) action("Notify all devices") { notifyPeers(account, "all") }
        }
    }

    private fun openSettings(action: String, warning: ParagraphView) {
        returningFromSettings = true
        runCatching { startActivity(Intent(action, Uri.parse("package:$packageName"))) }.onFailure {
            returningFromSettings = false
            warning.report("Open Centeral in Android Settings.")
        }
    }

    private fun permission(title: String, symbol: MaterialRoundedIcon, granted: Boolean, request: () -> Unit) {
        val body = appearance.typography[BODY_MEDIUM]
        val marker = NativeDetailCardMarker(this, body, density, fonts, appearance.detailCards,
            glyph = NativeGlyphView(this, symbol, colors.onPrimaryContainer, ::MaterialRoundedIconDrawable))
        val status = if (granted) "Allowed" else "Allow"
        val glyph = if (granted) MaterialRoundedIcon.Check else MaterialRoundedIcon.Add
        val row = NativePermissionRow(this, appearance.typography[TITLE_MEDIUM], body, density, fonts, marker,
            NativeGlyphView(this, glyph, colors.onSurface, ::MaterialRoundedIconDrawable),
            inputRoot = { page }, style = appearance.detailCards)
        row.filterTouchesWhenObscured = true
        row.bindPermission(title, null, granted, status, colors, requestLabel = status, onRequest = request)
        content.addView(row, -1, -2)
    }

    private fun show(state: JSONObject) {
        clear()
        if (state.optBoolean("offline")) {
            resumeAccount()
            return
        }
        waitingUntil = 0L
        lastState = state
        owner = state.optString("owner")
        page.addView(NativeDecorativeIconView(this, requireNotNull(getDrawable(R.drawable.centeral_mark)),
            colors.onSurface), dp(76), dp(76))
        label("Centeral", HEADLINE_MEDIUM)
        if (state.optString("account").isEmpty()) {
            action("Create account",true) { send("create") }
            action("Join account") { network { join() } }
            return
        }
        val requests = state.getJSONArray("requests")
        for (i in 0 until requests.length()) {
            val r = requests.getJSONObject(i)
            val id = r.getString("id")
            val name = r.getString("name")
            label("Link $name?", TITLE_LARGE)
            label(r.getString("platform")+" / "+r.getString("short"))
            action("Approve") {
                approval.show("Link device?", "Allow $name to access passwords and shared folders?", "Approve") {
                    send("accept",id)
                }
            }
            action("Deny") { send("deny",id) }
        }
        if (state.optBoolean("pairing")) action("Invite device",true) { send("invite") }
        val actions = LinearLayout(this)
        page.addView(actions, -2, -2)
        icon(actions, MaterialRoundedIcon.Loop, "Refresh") { send() }
        label("Linked devices", TITLE_LARGE)
        val devices = state.getJSONArray("devices")
        val account = state.getString("account")
        panel {
            for (i in 0 until devices.length()) device(devices.getJSONObject(i), account)
        }
        icon(actions, MaterialRoundedIcon.Settings, "Settings") { settings(state) }
    }
}
