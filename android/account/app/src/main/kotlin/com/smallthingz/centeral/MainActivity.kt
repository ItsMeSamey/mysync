package com.smallthingz.centeral

import android.app.Activity
import android.content.Intent
import android.content.pm.PackageManager.PERMISSION_GRANTED
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.os.*
import android.text.InputType
import android.view.*
import android.view.inputmethod.EditorInfo
import android.widget.*
import org.json.JSONObject
import smallthingz.ui.components.NativeUiAppearance
import smallthingz.ui.dsl.child

open class MainActivity : Activity() {
    private val colors by lazy { NativeUiAppearance.Default.resolveColorScheme(this, true) }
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
            gravity = Gravity.CENTER
            isSaveFromParentEnabled = false
            addOnLayoutChangeListener { _, l, _, r, _, _, _, _, _ ->
                val pad = maxOf(dp(28), (r-l-dp(390))/2)
                setPadding(pad,dp(28),pad,dp(28))
            }
        }
        setContentView(ScrollView(this).apply {
            isFillViewport = true
            setBackgroundColor(colors.background)
            importantForAutofill = View.IMPORTANT_FOR_AUTOFILL_NO_EXCLUDE_DESCENDANTS
            importantForContentCapture = View.IMPORTANT_FOR_CONTENT_CAPTURE_NO_EXCLUDE_DESCENDANTS
            setOnApplyWindowInsetsListener { v, insets ->
                val p = insets.getInsets(WindowInsets.Type.systemBars() or
                    WindowInsets.Type.displayCutout() or WindowInsets.Type.ime())
                v.setPadding(p.left,p.top,p.right,p.bottom)
                insets
            }
            addView(page, -1, -2)
        })
        send()
    }

    override fun onStop() {
        if (sensitive) {
            clear()
            action("Back to account") { send() }
        }
        super.onStop()
    }
    override fun onDestroy() {
        generation++
        afterPermission = null
        super.onDestroy()
    }

    private fun clear(privateScreen: Boolean = false) {
        generation++
        page.removeAllViews()
        sensitive = privateScreen
        if (privateScreen) window.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
        else window.clearFlags(WindowManager.LayoutParams.FLAG_SECURE)
        (page.parent as ScrollView).scrollTo(0,0)
    }

    private fun label(value: String, size: Int = 16) = page.child(TextView(this)) {
        text = value
        textSize = size.toFloat()
        gravity = Gravity.CENTER
        setTextColor(if (size >= 20) colors.onSurface else colors.onSurfaceVariant)
        setPadding(0, dp(6), 0, dp(10))
        isAccessibilityHeading = size >= 24
    }

    private fun action(value: String, primary: Boolean = false, click: () -> Unit) {
        page.child(Button(this), LinearLayout.LayoutParams(-1,-2).apply { topMargin = dp(10) }) {
            text = value
            isAllCaps = false
            textSize = 16f
            filterTouchesWhenObscured = true
            minimumHeight = dp(52)
            setTextColor(if (primary) colors.onPrimary else colors.onSecondaryContainer)
            background = GradientDrawable().apply {
                setColor(if (primary) this@MainActivity.colors.primary else this@MainActivity.colors.secondaryContainer)
                cornerRadius = dp(28).toFloat()
            }
            setOnClickListener { click() }
        }
    }

    private fun field(prompt: String, initial: String = "", secret: Boolean = false) =
        page.child(EditText(this), LinearLayout.LayoutParams(-1,-2)) {
            hint = prompt
            setSingleLine()
            isSaveEnabled = false
            filterTouchesWhenObscured = true
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS or
                (if (secret) InputType.TYPE_TEXT_VARIATION_PASSWORD else 0)
            imeOptions = EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING
            setText(initial)
        }

    private fun network(start: () -> Unit) {
        val permission = "android.permission.ACCESS_LOCAL_NETWORK"
        if (Build.VERSION.SDK_INT < 37 || checkSelfPermission(permission) == PERMISSION_GRANTED) start()
        else {
            afterPermission = start
            requestPermissions(arrayOf(permission), 1)
        }
    }

    override fun onRequestPermissionsResult(code: Int, permissions: Array<out String>, results: IntArray) {
        super.onRequestPermissionsResult(code, permissions, results)
        if (code == 2) return
        val start = afterPermission
        afterPermission = null
        if (code == 1 && results.firstOrNull() == PERMISSION_GRANTED) start?.invoke()
        else errorPage("Allow local network access to connect your devices.")
    }

    private fun errorPage(message: String) {
        clear()
        label(message)
        action("Refresh",true) { send() }
    }

    private fun send(op: String = "status", id: String = "", name: String = "", code: String = "") {
        val request = JSONObject().put("op",op).put("owner",owner).put("id",id).put("name",name).put("code",code)
        clear(op == "invite")
        val ticket = generation
        page.child(ProgressBar(this))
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
                    op == "create" || op == "join" -> network { startSync() }
                    else -> send()
                }
            }
        }.start()
    }

    private fun invite(reply: JSONObject) {
        clear(true)
        val ticket = generation
        label("Link a device",26)
        label("Enter this code on your other device within five minutes.")
        label(reply.getString("code"),18).typeface = Typeface.MONOSPACE
        action("Check requests",true) { send() }
        page.postDelayed({ if (ticket == generation) send() },
            (reply.getLong("expires_ms")-System.currentTimeMillis()).coerceIn(0L,300000L))
    }

    private fun join() {
        clear(true)
        label("Join account",26)
        val device = field("Device name", Build.MODEL)
        val secret = field("Invite code",secret=true)
        action("Join",true) {
            val name = device.text.toString().trim()
            val code = secret.text.toString().trim()
            if (name.isEmpty()) device.error = "Enter a name"
            else if (code.isEmpty()) secret.error = "Enter the code"
            else { secret.text.clear(); send("join",name=name,code=code) }
        }
        action("Cancel") { secret.text.clear(); send() }
    }

    private fun confirm(title: String, detail: String, verb: String, accept: () -> Unit) {
        clear()
        label(title,24)
        label(detail)
        action(verb,true,accept)
        action("Cancel") { send() }
    }

    private fun notifyPeers(account: String, target: String) {
        clear()
        page.child(ProgressBar(this))
        val ticket = generation
        val app = applicationContext
        Thread {
            val result = runCatching {
                app.launch("passwords", "--notify", account, target).reply(byteArrayOf(), 25, 32)
            }.getOrNull()
            runOnUiThread {
                if (ticket != generation || isFinishing) return@runOnUiThread
                clear()
                label(if (result == null) "Could not reach every device." else "Notification sent.")
                action("Back", true) { send() }
            }
        }.start()
    }

    private fun device(item: JSONObject, account: String) {
        val id = item.getString("id")
        val name = item.getString("name")
        val local = item.getBoolean("local")
        action(if (local) "$name (this device)" else name) {
            clear()
            label("Device name",24)
            val next = field("Name",name)
            action("Save",true) { send("rename",id,next.text.toString()) }
            if (!local) action("Notify device") { notifyPeers(account, id) }
            if (!local) action("Revoke access") {
                confirm("Revoke access?", "$name keeps existing copies of your data.", "Revoke") {
                    send("revoke",id)
                }
            }
            action("Cancel") { send() }
        }
    }

    private fun startSync() {
        try {
            startForegroundService(Intent(this, PeerService::class.java))
            clear()
            label("Starting sync")
            val ticket = generation
            fun check(remaining: Int) {
                page.postDelayed({
                    if (ticket == generation) {
                        if (remaining == 0 || java.io.File(filesDir,"run/centeral/endpoint.json").isFile)
                            send()
                        else check(remaining-1)
                    }
                }, 1000)
            }
            check(50)
        } catch (_: Exception) { errorPage("Could not start sync.") }
    }

    private fun show(state: JSONObject) {
        clear()
        owner = state.optString("owner")
        page.child(ImageView(this), LinearLayout.LayoutParams(dp(80), dp(80))) {
            setImageResource(R.mipmap.ic_launcher)
        }
        label("Centeral",32)
        if (state.optString("account").isEmpty()) {
            if (state.optBoolean("offline")) {
                label("Sync is off")
                action("Start sync",true) { network { startSync() } }
            } else {
                label("Keep your devices in sync.")
                action("Create account",true) { send("create") }
                action("Join account") { network { join() } }
            }
            return
        }
        val requests = state.getJSONArray("requests")
        for (i in 0 until requests.length()) {
            val r = requests.getJSONObject(i)
            val id = r.getString("id")
            val name = r.getString("name")
            label("Link $name?",22)
            label(r.getString("platform")+" / "+r.getString("short"))
            action("Approve") {
                confirm("Link device?", "Allow $name to join this account and sync passwords?", "Approve") {
                    send("accept",id)
                }
            }
            action("Deny") { send("deny",id) }
        }
        if (state.optBoolean("pairing")) action("Invite device",true) { send("invite") }
        action("Refresh") { send() }
        label("Linked devices",22)
        val devices = state.getJSONArray("devices")
        val account = state.getString("account")
        for (i in 0 until devices.length()) device(devices.getJSONObject(i), account)
        action("Account details") {
            clear()
            label("Account ID",24)
            label(state.getString("account")).typeface = Typeface.MONOSPACE
            if (devices.length() > 1) action("Notify all devices") { notifyPeers(account, "all") }
            val alerts = android.Manifest.permission.POST_NOTIFICATIONS
            if (checkSelfPermission(alerts) != PERMISSION_GRANTED) action("Allow notifications") {
                requestPermissions(arrayOf(alerts), 2)
            }
            action("Stop sync") {
                stopService(Intent(this, PeerService::class.java))
                clear()
                page.postDelayed({ if (!isDestroyed) send() },1500)
            }
            action("Back") { send() }
        }
    }
}
