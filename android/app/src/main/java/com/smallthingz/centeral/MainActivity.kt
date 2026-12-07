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
import androidx.lifecycle.ViewModelProvider
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import com.smallthingz.centeral.network.VpnStatus
import com.smallthingz.centeral.network.endpointDeviceHostname
import com.smallthingz.centeral.transfer.*
import com.smallthingz.centeral.sharedfolders.SharedFoldersActivity
import com.smallthingz.centeral.sharedfolders.SharedFoldersController
import com.smallthingz.centeral.sharedfolders.SharedFoldersPickerAttachment
import com.smallthingz.centeralsync.EmbeddedFilesController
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
    fun copy(context: Context, value: String, label: String = "Centeral recovery key"): Boolean {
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
        throw IllegalStateException(detail?.optString("message") ?: "Centeral rejected the request")
    }
    check(response.optString("result") == expectedResult) {
        "Centeral returned an unexpected response; reload provider data before retrying"
    }
    return response
}

internal fun org.json.JSONArray.dashboardObjects(): List<JSONObject> =
    (0 until length()).mapNotNull { optJSONObject(it) }

internal fun JSONObject.array(name: String): List<JSONObject> =
    optJSONArray(name)?.dashboardObjects().orEmpty()

internal fun JSONObject.incomingRequestRows(): IncomingRequestRows = IncomingRequestRows(
    connections = array("connection_requests").filter { it.optBoolean("incoming") }
        .mapNotNull { (it.opt("id") as? String)?.takeIf(String::isNotBlank) }.toSet(),
    devices = array("device_pairing_requests")
        .mapNotNull { (it.opt("id") as? String)?.takeIf(String::isNotBlank) }.toSet(),
)

internal fun JSONObject.connectionDisplayName(): String =
    (opt("display_name") as? String)?.takeIf { it.isNotBlank() }
        ?: softKey(optString("public_key"))

// This is the saved account relationship, not a live transport observation.
internal fun JSONObject.connectionRelationshipLabel(): String = when (opt("status") as? String) {
    "connected" -> "Connection saved"
    "pending_outgoing" -> "Waiting for approval"
    "pending_incoming" -> "Connection request received"
    "blocked" -> "Connection blocked"
    else -> "Connection status unavailable"
}

internal fun JSONObject.connectionRequestMessage(): String? =
    opt("message") as? String

internal fun JSONObject.connectionRemoveTarget(
    publicKey: String,
    outgoingRequestId: String? = null,
): ConnectionRemoveTarget? {
    if (publicKey.isBlank()) return null
    val people = array("people").filter { it.optString("public_key") == publicKey }
    if (outgoingRequestId == null) {
        return people.singleOrNull()?.let { ConnectionRemoveTarget(publicKey, it.connectionDisplayName()) }
    }
    if (outgoingRequestId.isBlank() || people.isNotEmpty()) return null
    return array("connection_requests").filter { it.opt("public_key") == publicKey }
        .singleOrNull()?.takeIf {
            it.opt("incoming") == false && it.opt("id") == outgoingRequestId
        }?.let { ConnectionRemoveTarget(publicKey, softKey(publicKey), outgoingRequestId) }
}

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

internal fun JSONObject.groupDeleteTarget(groupId: String): GroupDeleteTarget? =
    array("groups").singleOrNull { it.optString("id") == groupId }?.let { group ->
        GroupDeleteTarget(
            id = groupId,
            name = group.optString("name"),
            members = group.array("members").map { member ->
                member.optString("public_key") to member.optString("role")
            },
        )
    }

internal fun softKey(value: String): String = value.chunked(8).joinToString("\u200B")

internal data class InstalledOverviewRoute(val ipv4: String, val hostname: String?) {
    val label: String get() = if (hostname == null) ipv4 else "$ipv4 · $hostname"
}

internal fun installedOverviewRoutes(snapshot: JSONObject, expected: BuiltInTunnelBinding, inventoryCurrent: Boolean,
    mesh: DeviceMeshUiState, native: VpnStatus?): Map<String, InstalledOverviewRoute> {
    if (!inventoryCurrent || !snapshot.optString("local_public_key").equals(expected.accountId, true) ||
        mesh.binding != expected) return emptyMap()
    val addresses = installedDeviceAddresses(mesh, native)
    if (addresses.isEmpty()) return emptyMap()
    val namesConfigured = (native as? VpnStatus.MeshConnected)?.deviceNames == true
    val devices = snapshot.array("devices").groupBy { it.optString("id") }
    return addresses.mapNotNull { (id, address) ->
        val device = devices[id]?.singleOrNull() ?: return@mapNotNull null
        if (device.optBoolean("current") || device.optBoolean("revoked")) return@mapNotNull null
        val hostname = if (namesConfigured) endpointDeviceHostname(expected.accountId, id) else null
        id to InstalledOverviewRoute(address, hostname)
    }.toMap()
}

internal fun overviewDeviceMatchesSearch(device: JSONObject, query: String, routes: Map<String, InstalledOverviewRoute>): Boolean {
    val id = device.optString("id")
    val platform = device.optString("platform")
    val route = routes[id]
    return query.isEmpty() || deviceDisplayName(device.opt("name") as? String, device.optBoolean("current")).contains(query, ignoreCase = true) ||
        devicePlatformLabel(platform).contains(query, ignoreCase = true) || platform.contains(query, ignoreCase = true) ||
        id.contains(query, ignoreCase = true) || route?.ipv4?.contains(query, ignoreCase = true) == true ||
        route?.hostname?.contains(query, ignoreCase = true) == true
}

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
internal class PeopleDetailNavigation(private val accountId: String, private val generation: Long) {
    private var selectedKey: String? = null

    fun open(snapshot: JSONObject, currentGeneration: Long, publicKey: String): Boolean {
        reconcile(snapshot, currentGeneration)
        if (!available(snapshot, currentGeneration, publicKey)) return false
        selectedKey = publicKey
        return true
    }

    fun reconcile(snapshot: JSONObject, currentGeneration: Long): String? {
        selectedKey?.let { if (!available(snapshot, currentGeneration, it)) selectedKey = null }
        return selectedKey
    }

    fun dismiss() { selectedKey = null }

    private fun available(snapshot: JSONObject, currentGeneration: Long, publicKey: String): Boolean =
        currentGeneration == generation && snapshot.optString("local_public_key") == accountId &&
            Regex("[0-9a-f]{64}").matches(publicKey) &&
            snapshot.array("people").count { it.optString("public_key") == publicKey } == 1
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
    return ProcessRecoveryClipboard.copy(context, payload, label = "Centeral device invitation")
}

internal fun ThemeMode.resolvesDark(configuration: Configuration): Boolean = when (this) {
    ThemeMode.Light -> false
    ThemeMode.Dark -> true
    ThemeMode.System -> (configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK) == Configuration.UI_MODE_NIGHT_YES
}

class MainActivity : ComponentActivity() {
    private val inputEpoch = FilesTabInputEpoch()
    private val clipboardFocusOwner = Any()
    private lateinit var ui: CenteralNativeUi
    private lateinit var files: FileTransfersWorkspace
    private lateinit var embedded: EmbeddedFilesController
    private lateinit var shared: SharedFileActivity
    private lateinit var folders: SharedFoldersActivity
    private lateinit var foldersController: SharedFoldersController
    private lateinit var sharedReview: NativeSharedFileReviewHost
    private var picker: SharedFoldersPickerAttachment? = null
    private lateinit var account: AccountOperationOwner<Identity>
    private lateinit var transferAccounts: TransferAccountCoordinator
    private lateinit var tunnels: BuiltInTunnelModel
    private lateinit var internet: InternetRoutingModel
    private lateinit var mesh: DeviceMeshModel
    private lateinit var internetConsent: InternetConsentHost
    private lateinit var meshConsent: DeviceMeshConsentHost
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
        return inputEpoch.dispatchKey { super.dispatchKeyEvent(event) }
    }

    override fun onUserInteraction() {
        if (::host.isInitialized) host.cancelNavigationFocusRestore()
        inputEpoch.advance()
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
        val app = application as CenteralApplication
        appearance = MainRootAppearance.get(this)
        mode = appearance.mode
        ui = CenteralNativeUi(this, mode.resolvesDark(resources.configuration))
        shared = SharedFileActivity.attach(this, savedInstanceState)
        if (savedInstanceState == null) shared.receive(intent)
        RustBridge.initialize(this)
        foldersController = SharedFoldersController.get(app)
        folders = SharedFoldersActivity.attach(this, savedInstanceState,
            foldersController::destinationResult, foldersController::destinationAbandoned,
            foldersController::treeResult, foldersController::treeAbandoned,
            foldersController::sourceResult, foldersController::sourceAbandoned)
        picker = foldersController.attachPicker(folders::launch, folders::launchTree, folders::launchSource)
        embedded = EmbeddedFilesController(this, savedInstanceState)
        embedded.setDark(mode.resolvesDark(resources.configuration))
        files = FileTransfersWorkspace(this, ui, embedded, shared, foldersController, inputEpoch, savedInstanceState)
        sharedReview = NativeSharedFileReviewHost(ui, shared, savedInstanceState)
        tunnels = ViewModelProvider(this, BuiltInTunnelModel.Factory(application, BuildConfig.BUILTIN_TUNNELS_APP_ID,
            BuiltInTunnelRequest { binding, json ->
                app.builtinRequests.tunnels(json, binding.accountId, binding.accountGeneration, binding.providerGeneration)
            }))[BuiltInTunnelModel::class.java]
        internet = ViewModelProvider(this, InternetRoutingModel.Factory(application))[InternetRoutingModel::class.java]
        mesh = ViewModelProvider(this, DeviceMeshModel.Factory(application))[DeviceMeshModel::class.java]
        internetConsent = InternetConsentHost(ui, internet, savedInstanceState?.getBundle("main.internetConsent"))
        meshConsent = DeviceMeshConsentHost(ui, mesh, savedInstanceState?.getBundle("main.meshConsent"))
        account = ProcessAccountOperations.get(this)
        transferAccounts = TransferAccountCoordinator.get(this)
        val debug = applicationInfo.flags and ApplicationInfo.FLAG_DEBUGGABLE != 0 &&
            intent.action != Intent.ACTION_SEND && intent.action != Intent.ACTION_SEND_MULTIPLE
        host = MainRootHost(this, ui, files, sharedReview, shared, tunnels, internet, mesh, account,
            transferAccounts, savedInstanceState, if (debug) intent.getStringExtra("debug_tab") else null,
            debug && intent.getBooleanExtra("debug_confirm_logout", false), appearance, ::schedule)
        if (intent.action == OPEN_NETWORK && internet.claimInitialNavigation()) host.openInternet()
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
        // Restore the account and picker ownership before the registry can deliver pending results at START.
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
        embedded.setDark(dark)
        schedule()
    }

    override fun onConfigurationChanged(newConfig: Configuration) {
        super.onConfigurationChanged(newConfig)
        if (::embedded.isInitialized) bindPalette()
    }

    override fun onNewIntent(intent: Intent) {
        inputEpoch.cancel()
        super.onNewIntent(intent)
        setIntent(intent)
        shared.receive(intent)
        if (intent.action == OPEN_NETWORK) {
            internet.claimInitialNavigation()
            host.openInternet()
        }
        schedule()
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
        picker?.resume()
        embedded.onResume()
        foldersController.retryVisible()
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q)
            ProcessRecoveryClipboard.get(this).activate(clipboardFocusOwner, window.decorView.hasWindowFocus())
        schedule()
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        if (!hasFocus) {
            inputEpoch.cancel()
            if (::appearance.isInitialized) appearance.windowInactive()
        }
        super.onWindowFocusChanged(hasFocus)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q)
            ProcessRecoveryClipboard.get(this).focusChanged(clipboardFocusOwner, hasFocus)
        schedule()
    }

    override fun onPause() {
        resumed = false
        picker?.pause()
        inputEpoch.cancel()
        embedded.onPause()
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
        shared.save(outState)
        folders.save(outState)
        files.save(outState)
        embedded.save(outState)
        sharedReview.save(outState)
        host.save(outState)
        outState.putBundle("main.meshConsent", meshConsent.saveState())
        outState.putBundle("main.internetConsent", internetConsent.saveState())
        super.onSaveInstanceState(outState)
    }

    override fun onDestroy() {
        closed = true
        handler.removeCallbacks(update)
        subscriptions.forEach { it.close() }
        host.close()
        internetConsent.close()
        meshConsent.close()
        sharedReview.close()
        files.close()
        embedded.close()
        picker?.close()
        picker = null
        folders.destroy(isFinishing && !isChangingConfigurations)
        if (isFinishing && !isChangingConfigurations) shared.finish()
        shared.destroy()
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) ProcessRecoveryClipboard.get(this).deactivate(clipboardFocusOwner)
        ui.close()
        super.onDestroy()
    }

    private companion object {
        const val OPEN_NETWORK = "com.smallthingz.centeral.network.OPEN"
    }
}
