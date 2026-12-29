package com.smallthingz.centeral

import android.Manifest
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.pm.ApplicationInfo
import android.content.pm.PackageManager
import android.content.res.Configuration
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.PersistableBundle
import androidx.activity.BackEventCompat
import androidx.activity.ComponentActivity
import androidx.activity.OnBackPressedCallback
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import androidx.core.view.WindowInsetsCompat
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import com.smallthingz.centeral.transfer.*
import java.security.MessageDigest
import org.json.JSONObject

internal const val PROVIDER_APP_ID = "com.smallthingz.centeral.android"
private const val CLIPBOARD_IS_SENSITIVE = "android.content.extra.IS_SENSITIVE"
private const val RECOVERY_CLIPBOARD_CLEAR_DELAY_MS = 60_000L

private fun recoveryClipboardDigest(value: CharSequence): ByteArray =
    MessageDigest.getInstance("SHA-256").digest(value.toString().toByteArray(Charsets.UTF_8))

internal sealed interface RecoveryClipboardRead {
    data object Unavailable : RecoveryClipboardRead
    data object Foreign : RecoveryClipboardRead
    class OwnedDigest(val digest: ByteArray) : RecoveryClipboardRead
}

internal class RecoveryClipboardExpiry(
    private val now: () -> Long,
    private val newToken: () -> String,
    private val schedule: (Long, () -> Unit) -> Unit,
    private val read: (String) -> RecoveryClipboardRead,
    private val clear: () -> Unit,
    private val lifetimeMs: Long = 60_000L,
) {
    private class Pending(
        val generation: Long,
        val token: String,
        val digest: ByteArray,
        val deadline: Long,
    )
    private var generation = 0L
    private var pending: Pending? = null
    private var focusOwner: Any? = null
    private var focused = false

    // publish is called synchronously and is never retained by this owner.
    fun copy(digest: ByteArray, publish: (String) -> Unit): Boolean {
        val token = newToken()
        try {
            publish(token)
        } catch (_: Exception) {
            return false
        }
        val current = Pending(++generation, token, digest.copyOf(), now() + lifetimeMs)
        pending = current
        try {
            val copyGeneration = current.generation
            schedule(lifetimeMs) { expire(copyGeneration) }
        } catch (_: Exception) {
            // Keep the lease for the next focused check if scheduling is unavailable.
        }
        return true
    }

    fun activate(owner: Any, hasWindowFocus: Boolean) {
        focusOwner = owner
        focused = hasWindowFocus
        if (focused) pending?.let { expire(it.generation) }
    }

    fun focusChanged(owner: Any, hasWindowFocus: Boolean) {
        if (focusOwner !== owner) return
        focused = hasWindowFocus
        if (focused) pending?.let { expire(it.generation) }
    }

    fun deactivate(owner: Any) {
        if (focusOwner !== owner) return
        focused = false
        focusOwner = null
    }

    // A deadline may run while an app-owned Dialog has focus. Try the platform
    // read; unavailable/background-denied access keeps the lease for a later focus.
    private fun expire(expectedGeneration: Long) {
        val current = pending ?: return
        if (current.generation != expectedGeneration || now() < current.deadline) return
        val observed = try { read(current.token) } catch (_: Exception) { return }
        if (pending !== current) return
        when (observed) {
            RecoveryClipboardRead.Unavailable -> return
            RecoveryClipboardRead.Foreign -> pending = null
            is RecoveryClipboardRead.OwnedDigest -> {
                if (!MessageDigest.isEqual(observed.digest, current.digest)) {
                    pending = null
                    return
                }
                try { clear() } catch (_: Exception) { return }
                if (pending === current) pending = null
            }
        }
    }
}

private const val RECOVERY_CLIPBOARD_OWNER = "com.smallthingz.centeral.RECOVERY_COPY_OWNER"

internal object ProcessRecoveryClipboard {
    private var owner: RecoveryClipboardExpiry? = null

    @androidx.annotation.RequiresApi(Build.VERSION_CODES.Q)
    fun get(context: Context): RecoveryClipboardExpiry {
        check(Looper.myLooper() == Looper.getMainLooper())
        return owner ?: run {
            val clipboard = context.applicationContext.getSystemService(ClipboardManager::class.java)
            val handler = Handler(Looper.getMainLooper())
            RecoveryClipboardExpiry(
                now = { android.os.SystemClock.elapsedRealtime() },
                newToken = { java.util.UUID.randomUUID().toString() },
                schedule = { delay, action -> handler.postDelayed({ action() }, delay) },
                read = read@ { token ->
                    val clip = clipboard.primaryClip ?: return@read RecoveryClipboardRead.Unavailable
                    if (clip.itemCount != 1 ||
                        clip.description.extras?.getString(RECOVERY_CLIPBOARD_OWNER) != token
                    ) return@read RecoveryClipboardRead.Foreign
                    val text = clip.getItemAt(0).text ?: return@read RecoveryClipboardRead.Foreign
                    RecoveryClipboardRead.OwnedDigest(recoveryClipboardDigest(text))
                },
                clear = { clipboard.clearPrimaryClip() },
                lifetimeMs = RECOVERY_CLIPBOARD_CLEAR_DELAY_MS,
            ).also { owner = it }
        }
    }

    @androidx.annotation.RequiresApi(Build.VERSION_CODES.Q)
    fun copy(context: Context, value: String, label: String = "MySync recovery key"): Boolean {
        check(Looper.myLooper() == Looper.getMainLooper())
        val clipboard = context.applicationContext.getSystemService(ClipboardManager::class.java)
        return get(context).copy(recoveryClipboardDigest(value)) { token ->
            val clip = ClipData.newPlainText(label, value)
            clip.description.extras = PersistableBundle().apply {
                putBoolean(CLIPBOARD_IS_SENSITIVE, true)
                putString(RECOVERY_CLIPBOARD_OWNER, token)
            }
            clipboard.setPrimaryClip(clip)
        }
    }
}

internal data class Identity(val authenticated: Boolean, val publicId: String = "")
internal enum class ThemeMode { System, Light, Dark }

internal class ThemePreference(
    private val read: () -> String?,
    private val write: (String) -> Unit,
) {
    fun load(): ThemeMode = load(read)

    companion object {
        fun load(read: () -> String?): ThemeMode {
            val value = runCatching(read).getOrNull()
            return ThemeMode.entries.firstOrNull { it.name == value } ?: ThemeMode.System
        }
    }

    fun save(mode: ThemeMode) = write(mode.name)
}

internal fun launchCameraRecovery(
    settingsRequired: Boolean,
    hasPermission: () -> Boolean,
    launchScanner: () -> Unit,
    launchSettings: () -> Unit,
): String? {
    val settings = settingsRequired && !hasPermission()
    return runCatching {
        if (settings) launchSettings() else launchScanner()
    }.exceptionOrNull()?.let {
        if (settings) "Camera settings could not be opened. Enter the pairing code or try again."
        else "The QR scanner could not be opened. Enter the pairing code or try again."
    }
}

// Draft payloads live only in the Activity's retained ViewModel, never saved state.
internal class OnboardingDrafts : androidx.lifecycle.ViewModel() {
    var restoreOpen = false
        private set
    var recoveryKey = ""
        private set
    var invite = ""
        private set
    var scanned = false
        private set
    private var observedAccount: Pair<Boolean, String>? = null
    private var closed = false

    fun openRestore() {
        if (closed) return
        closeJoin()
        closeRestore()
        restoreOpen = true
    }

    fun editRecoveryKey(value: String) {
        if (!closed && restoreOpen) recoveryKey = value.trim()
    }

    fun closeRestore() {
        restoreOpen = false
        recoveryKey = ""
    }

    fun openJoin() {
        if (closed) return
        closeRestore()
        closeJoin()
    }

    fun editInvite(value: String, fromScanner: Boolean = false) {
        if (closed) return
        invite = value
        scanned = fromScanner
    }

    fun closeJoin() {
        invite = ""
        scanned = false
    }

    fun observeAccount(authenticated: Boolean?, publicId: String?) {
        if (closed || authenticated == null || publicId == null) return
        val current = authenticated to publicId
        val previous = observedAccount
        // Loading and repeated snapshots are not account changes. Admission
        // generations also change on failed submissions, so are not used here.
        if ((previous == null && authenticated) || (previous != null && previous != current)) {
            closeRestore()
            closeJoin()
        }
        observedAccount = current
    }

    override fun onCleared() {
        closed = true
        closeRestore()
        closeJoin()
        observedAccount = null
    }
}

internal fun onboardingDrafts(owner: androidx.lifecycle.ViewModelStoreOwner): OnboardingDrafts =
    androidx.lifecycle.ViewModelProvider(owner)[OnboardingDrafts::class.java]

internal object ProcessAccountOperations {
    private var filesPath: String? = null
    private var owner: AccountOperationOwner<Identity>? = null

    @Synchronized
    fun get(context: Context): AccountOperationOwner<Identity> {
        val applicationContext = context.applicationContext
        val filesDir = applicationContext.filesDir.absolutePath
        owner?.let {
            check(filesPath == filesDir) { "Account storage changed during this process" }
            return it
        }
        val handler = Handler(Looper.getMainLooper())
        return AccountOperationOwner(
            bootstrap = {
                parseIdentity(RustBridge.nativeBootstrap(filesDir)).also {
                    CenteralBackgroundService.providerReady(applicationContext)
                }
            },
            signedOut = Identity(false),
            dispatch = { action -> handler.post { action() } },
        ).also { filesPath = filesDir; owner = it }
    }
}

internal fun parseIdentity(json: String): Identity {
    val objectValue = JSONObject(json)
    return Identity(
        authenticated = objectValue.optBoolean("authenticated"),
        publicId = objectValue.optString("public_id"),
    )
}
internal fun checkedProviderRequest(
    appId: String,
    request: JSONObject,
    expectedResult: String = "applied",
): JSONObject {
    val response = JSONObject(RustBridge.nativeRequest(appId, request.toString()))
    if (response.optString("result") == "error") {
        val detail = response.optJSONObject("data")
        throw IllegalStateException(detail?.optString("message") ?: "MySync rejected the request")
    }
    check(response.optString("result") == expectedResult) {
        "MySync returned an unexpected response; reload provider data before retrying"
    }
    return response
}

internal fun org.json.JSONArray.dashboardObjects(): List<JSONObject> =
    (0 until length()).mapNotNull { optJSONObject(it) }

internal fun JSONObject.array(name: String): List<JSONObject> =
    optJSONArray(name)?.dashboardObjects().orEmpty()

internal fun JSONObject.incomingRequestRows(): IncomingRequestRows = IncomingRequestRows(
    devices = array("device_pairing_requests")
        .mapNotNull { (it.opt("id") as? String)?.takeIf(String::isNotBlank) }.toSet(),
)

internal fun JSONObject.deviceRevokeTarget(deviceId: String): DeviceRevokeTarget? =
    array("devices").singleOrNull { it.optString("id") == deviceId }?.let {
        DeviceRevokeTarget(
            id = deviceId,
            name = it.optString("name"),
            revoked = it.optBoolean("revoked"),
            current = it.optBoolean("current"),
        )
    }

internal fun JSONObject.appRemoveTarget(appId: String): AppRemoveTarget? =
    array("apps").singleOrNull { it.optString("id") == appId }?.let {
        AppRemoveTarget(appId, it.optString("display_name"))
    }

internal fun softKey(value: String): String = value.chunked(8).joinToString("\u200B")

internal fun deviceDisplayName(name: String?, current: Boolean): String =
    name?.let(::normalizedDeviceName)?.takeIf { it.isNotEmpty() }
        ?: if (current) "This device" else "Unnamed device"

// Match desktop labels for known identifiers; preserve custom platform strings.
internal fun devicePlatformLabel(platform: String): String = when (platform) {
    "linux" -> "Linux"
    "windows" -> "Windows"
    "macos" -> "macOS"
    "android" -> "Android"
    "ios" -> "iOS"
    "freebsd" -> "FreeBSD"
    else -> platform
}
internal fun inviteExpiryLabel(expiresAt: Long, now: Long): String {
    val remainingMillis = (expiresAt - now).coerceAtLeast(0L)
    val seconds = (remainingMillis + 999L) / 1_000L
    return when {
        seconds == 0L -> "Expired"
        seconds >= 60L -> "Expires in ${seconds / 60}m ${seconds % 60}s"
        else -> "Expires in ${seconds}s"
    }
}

internal fun copyDeviceInvite(
    context: Context,
    payload: String,
    expiresAt: Long,
    isCurrent: () -> Boolean,
    now: Long = System.currentTimeMillis(),
): Boolean {
    if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q || now >= expiresAt || !isCurrent()) return false
    return ProcessRecoveryClipboard.copy(context, payload, label = "MySync device invitation")
}

internal fun ThemeMode.resolvesDark(configuration: Configuration): Boolean = when (this) {
    ThemeMode.Light -> false
    ThemeMode.Dark -> true
    ThemeMode.System -> (configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK) == Configuration.UI_MODE_NIGHT_YES
}

class MainActivity : ComponentActivity() {
    private val clipboardFocusOwner = Any()
    private lateinit var ui: CenteralNativeUi
    private lateinit var account: AccountOperationOwner<Identity>
    private lateinit var transferAccounts: TransferAccountCoordinator
    private lateinit var host: MainRootHost
    private lateinit var appearance: MainRootAppearance
    private var mode = ThemeMode.System
    private val subscriptions = mutableListOf<AutoCloseable>()
    private var started = false
    private var resumed = false
    private var closed = false
    private var pending = false
    private val handler = Handler(Looper.getMainLooper())
    private val update = Runnable {
        pending = false
        if (!closed && ::host.isInitialized) {
            host.bind(account.snapshot(), transferAccounts.snapshot(), mode, started, resumed)
        }
    }

    @android.annotation.SuppressLint("RestrictedApi")
    override fun dispatchKeyEvent(event: android.view.KeyEvent): Boolean {
        if (::host.isInitialized) host.cancelNavigationFocusRestore()
        return super.dispatchKeyEvent(event)
    }

    override fun onUserInteraction() {
        if (::host.isInitialized) host.cancelNavigationFocusRestore()
        super.onUserInteraction()
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        val prefs = getPreferences(Context.MODE_PRIVATE)
        mode = ThemePreference.load { prefs.getString("appearance_theme", null) }
        when (mode) {
            ThemeMode.Light -> setTheme(R.style.Theme_Centeral_Light)
            ThemeMode.Dark -> setTheme(R.style.Theme_Centeral_Dark)
            ThemeMode.System -> Unit
        }
        super.onCreate(savedInstanceState)
        appearance = MainRootAppearance.get(this)
        mode = appearance.mode
        ui = CenteralNativeUi(this, mode.resolvesDark(resources.configuration))
        RustBridge.initialize(this)
        account = ProcessAccountOperations.get(this)
        transferAccounts = TransferAccountCoordinator.get(this)
        val debug = applicationInfo.flags and ApplicationInfo.FLAG_DEBUGGABLE != 0 &&
            intent.action != Intent.ACTION_SEND && intent.action != Intent.ACTION_SEND_MULTIPLE
        host = MainRootHost(this, ui, account,
            transferAccounts, savedInstanceState, if (debug) intent.getStringExtra("debug_tab") else null,
            debug && intent.getBooleanExtra("debug_confirm_logout", false), appearance, ::schedule)
        setContentView(host.view)
        ui.bindWindow(host.view) { insets ->
            val area = insets.getInsets(WindowInsetsCompat.Type.systemBars() or
                WindowInsetsCompat.Type.displayCutout() or WindowInsetsCompat.Type.ime())
            host.view.setPadding(area.left, area.top, area.right, area.bottom)
        }
        subscriptions += appearance.observe {
            mode = appearance.mode
            bindPalette()
        }
        val drafts = onboardingDrafts(this)
        subscriptions += account.subscribe { state ->
            drafts.observeAccount(state.identity?.authenticated, state.identity?.publicId)
            schedule()
        }
        subscriptions += transferAccounts.subscribe { schedule() }
        onBackPressedDispatcher.addCallback(this, object : OnBackPressedCallback(true) {
            override fun handleOnBackStarted(backEvent: BackEventCompat) {
                host.startSettingsBackPreview(backEvent.swipeEdge == BackEventCompat.EDGE_RIGHT, backEvent.progress)
            }

            override fun handleOnBackProgressed(backEvent: BackEventCompat) {
                host.updateSettingsBackPreview(backEvent.progress)
            }

            override fun handleOnBackCancelled() {
                host.endSettingsBackPreview()
            }

            override fun handleOnBackPressed() {
                try {
                    if (!host.onBack()) {
                        isEnabled = false
                        try { onBackPressedDispatcher.onBackPressed() } finally { isEnabled = true }
                    }
                } finally {
                    host.endSettingsBackPreview()
                }
            }
        })
        CenteralBackgroundService.start(this)
        if (savedInstanceState == null && Build.VERSION.SDK_INT >= 33 &&
            ContextCompat.checkSelfPermission(this, Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED) {
            ActivityCompat.requestPermissions(this, arrayOf(Manifest.permission.POST_NOTIFICATIONS), 1001)
        }
        // Restore the account before the registry can deliver pending results at START.
        host.bind(account.snapshot(), transferAccounts.snapshot(), mode, started = false, resumed = false)
    }

    private fun schedule() {
        if (Looper.myLooper() != Looper.getMainLooper()) {
            handler.post { schedule() }
        } else if (!pending && !closed) {
            pending = true
            handler.post(update)
        }
    }

    private fun bindPalette() {
        val dark = mode.resolvesDark(resources.configuration)
        ui.setDark(dark)
        schedule()
    }

    override fun onConfigurationChanged(newConfig: Configuration) {
        super.onConfigurationChanged(newConfig)
        if (::ui.isInitialized) bindPalette()
    }

    override fun onStart() {
        super.onStart()
        started = true
        CenteralBackgroundService.retryPendingProviderReady(applicationContext)
        account.reconcile()
        schedule()
    }

    override fun onResume() {
        super.onResume()
        resumed = true
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q)
            ProcessRecoveryClipboard.get(this).activate(clipboardFocusOwner, window.decorView.hasWindowFocus())
        schedule()
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        if (!hasFocus) {
            if (::appearance.isInitialized) appearance.windowInactive()
        }
        super.onWindowFocusChanged(hasFocus)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q)
            ProcessRecoveryClipboard.get(this).focusChanged(clipboardFocusOwner, hasFocus)
        schedule()
    }

    override fun onPause() {
        resumed = false
        appearance.windowInactive()
        host.pause()
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) ProcessRecoveryClipboard.get(this).deactivate(clipboardFocusOwner)
        super.onPause()
    }

    override fun onStop() {
        started = false
        host.stop()
        super.onStop()
    }

    override fun onSaveInstanceState(outState: Bundle) {
        host.save(outState)
        super.onSaveInstanceState(outState)
    }

    override fun onDestroy() {
        closed = true
        handler.removeCallbacks(update)
        subscriptions.forEach { it.close() }
        host.close()
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) ProcessRecoveryClipboard.get(this).deactivate(clipboardFocusOwner)
        ui.close()
        super.onDestroy()
    }
}
