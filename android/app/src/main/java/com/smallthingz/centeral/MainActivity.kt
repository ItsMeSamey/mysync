package com.smallthingz.centeral

import androidx.lifecycle.ViewModelProvider
import com.smallthingz.centeral.transfer.TransferAccountCoordinator
import com.smallthingz.centeral.transfer.FileTransfersWorkspace
import com.smallthingz.centeral.transfer.FileTransferRuntime
import com.smallthingz.centeral.transfer.IncomingFileReview
import com.smallthingz.centeral.transfer.LocalSharedFileActivity
import com.smallthingz.centeral.transfer.ReviewIncomingFilesButton
import com.smallthingz.centeral.transfer.rememberIncomingFileReview
import com.smallthingz.centeral.transfer.sharedFileSnapshot
import com.smallthingz.centeralsync.EmbeddedFilesController
import com.smallthingz.centeralsync.EmbeddedFilesHost
import com.smallthingz.centeral.network.VpnStatus
import com.smallthingz.centeral.network.endpointDeviceHostname

import android.Manifest
import android.app.Activity
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.ContextWrapper
import android.content.Intent
import android.content.pm.ApplicationInfo
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.PersistableBundle
import android.provider.Settings
import android.view.WindowManager
import androidx.activity.ComponentActivity
import androidx.activity.compose.LocalActivity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.activity.compose.setContent
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.compose.animation.AnimatedContent
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInVertically
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.consumeWindowInsets
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.WindowInsetsSides
import androidx.compose.foundation.layout.only
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.focusable
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.relocation.BringIntoViewRequester
import androidx.compose.foundation.relocation.bringIntoViewRequester
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.border
import androidx.compose.ui.focus.onFocusChanged
import androidx.compose.ui.input.InputMode
import androidx.compose.ui.platform.LocalInputModeManager
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.ExpandLess
import androidx.compose.material.icons.filled.ExpandMore
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.AlertDialogDefaults
import androidx.compose.material3.BasicAlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.NavigationBarItem
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.TextField
import androidx.compose.material3.ProvideTextStyle
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.movableContentOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.runtime.withFrameNanos
import androidx.compose.runtime.saveable.listSaver
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.toArgb
import androidx.compose.ui.focus.FocusDirection
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.foundation.Canvas
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.drawBehind
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.unit.LayoutDirection
import androidx.compose.ui.platform.ClipEntry
import androidx.compose.ui.platform.LocalClipboard
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.input.key.Key
import androidx.compose.ui.input.key.KeyEventType
import androidx.compose.ui.input.key.isAltPressed
import androidx.compose.ui.input.key.isCtrlPressed
import androidx.compose.ui.input.key.isMetaPressed
import androidx.compose.ui.input.key.isShiftPressed
import androidx.compose.ui.input.key.key
import androidx.compose.ui.input.key.onPreviewKeyEvent
import androidx.compose.ui.input.key.type
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import com.google.zxing.BarcodeFormat
import com.google.zxing.qrcode.QRCodeWriter
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.json.JSONObject
import java.security.MessageDigest

private const val PROVIDER_APP_ID = "com.smallthingz.centeral.android"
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

private object ProcessRecoveryClipboard {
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
    fun load(): ThemeMode {
        val saved = runCatching(read).getOrNull()
        return ThemeMode.entries.firstOrNull { it.name == saved } ?: ThemeMode.System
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
    var restoreOpen by mutableStateOf(false)
        private set
    var recoveryKey by mutableStateOf("")
        private set
    var invite by mutableStateOf("")
        private set
    var scanned by mutableStateOf(false)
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

private suspend fun <T> nativeResult(operation: suspend () -> T): Result<T> = try {
    Result.success(operation())
} catch (cancelled: CancellationException) {
    throw cancelled
} catch (failure: Exception) {
    Result.failure(failure)
}

private fun parseIdentity(json: String): Identity {
    val objectValue = JSONObject(json)
    return Identity(
        authenticated = objectValue.optBoolean("authenticated"),
        publicId = objectValue.optString("public_id"),
    )
}

private tailrec fun Context.findActivity(): Activity? = when (this) {
    is Activity -> this
    is ContextWrapper -> baseContext.findActivity()
    else -> null
}

@Composable
private fun SensitiveScreenGuard() {
    val context = LocalContext.current
    DisposableEffect(context) {
        val window = context.findActivity()?.window
        if (window == null) {
            onDispose {}
        } else {
            val secureFlag = WindowManager.LayoutParams.FLAG_SECURE
            val wasSecure = window.attributes.flags.and(secureFlag) != 0
            if (!wasSecure) window.addFlags(secureFlag)
            onDispose {
                if (!wasSecure) window.clearFlags(secureFlag)
            }
        }
    }
}

class MainActivity : ComponentActivity() {
    private val filesTabInputEpoch = com.smallthingz.centeral.transfer.FilesTabInputEpoch()

    // Activity's public interception hook requires normal events to continue through super.
    // AndroidX core 1.19.0 marks its base class restricted; that inherited annotation also
    // flags this platform override. Keep AndroidX's full dispatch inside the original epoch.
    // https://developer.android.com/reference/android/app/Activity#dispatchKeyEvent(android.view.KeyEvent)
    @android.annotation.SuppressLint("RestrictedApi")
    override fun dispatchKeyEvent(event: android.view.KeyEvent): Boolean =
        filesTabInputEpoch.dispatchKey { super.dispatchKeyEvent(event) }

    override fun onUserInteraction() {
        filesTabInputEpoch.advance()
        super.onUserInteraction()
    }
    private lateinit var sharedFileUi: com.smallthingz.centeral.transfer.SharedFileActivity
    private lateinit var sharedFoldersUi: com.smallthingz.centeral.sharedfolders.SharedFoldersActivity
    private lateinit var sharedFoldersController: com.smallthingz.centeral.sharedfolders.SharedFoldersController
    private var sharedFoldersPickerAttachment: com.smallthingz.centeral.sharedfolders.SharedFoldersPickerAttachment? = null
    private val recoveryClipboardFocusOwner = Any()
    private lateinit var filesWorkspace: EmbeddedFilesController
    private lateinit var builtinTunnels: BuiltInTunnelModel
    private lateinit var internetRouting: InternetRoutingModel
    private lateinit var deviceMesh: DeviceMeshModel
    private var internetOpenRequest by mutableStateOf(0L)

    override fun onStart() {
        super.onStart()
        // A visible start must recover foreground ownership even while account work is busy.
        CenteralBackgroundService.retryPendingProviderReady(applicationContext)
    }

    override fun onResume() {
        super.onResume()
        sharedFoldersPickerAttachment?.resume()
        if (::filesWorkspace.isInitialized) filesWorkspace.onResume()
        if (::sharedFoldersController.isInitialized) sharedFoldersController.retryVisible()
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            ProcessRecoveryClipboard.get(applicationContext).activate(
                recoveryClipboardFocusOwner, window.decorView.hasWindowFocus(),
            )
        }
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        if (!hasFocus) filesTabInputEpoch.cancel()
        super.onWindowFocusChanged(hasFocus)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            ProcessRecoveryClipboard.get(applicationContext).focusChanged(
                recoveryClipboardFocusOwner, hasFocus,
            )
        }
    }

    override fun onPause() {
        sharedFoldersPickerAttachment?.pause()
        filesTabInputEpoch.cancel()
        if (::filesWorkspace.isInitialized) filesWorkspace.onPause()
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            ProcessRecoveryClipboard.get(applicationContext).deactivate(recoveryClipboardFocusOwner)
        }
        super.onPause()
    }

    override fun onDestroy() {
        sharedFoldersPickerAttachment?.close()
        sharedFoldersPickerAttachment = null
        if (::sharedFoldersUi.isInitialized) sharedFoldersUi.destroy(isFinishing && !isChangingConfigurations)
        if (::sharedFileUi.isInitialized) {
            if (isFinishing && !isChangingConfigurations) sharedFileUi.finish()
            sharedFileUi.destroy()
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            ProcessRecoveryClipboard.get(applicationContext).deactivate(recoveryClipboardFocusOwner)
        }
        super.onDestroy()
    }


    override fun onSaveInstanceState(outState: Bundle) {
        if (::sharedFileUi.isInitialized) sharedFileUi.save(outState)
        if (::sharedFoldersUi.isInitialized) sharedFoldersUi.save(outState)
        if (::filesWorkspace.isInitialized) filesWorkspace.save(outState)
        super.onSaveInstanceState(outState)
    }

    override fun onNewIntent(intent: Intent) {
        filesTabInputEpoch.cancel()
        super.onNewIntent(intent)
        setIntent(intent)
        sharedFileUi.receive(intent)
        if (intent.action == "com.smallthingz.centeral.network.OPEN") {
            internetRouting.claimInitialNavigation()
            internetOpenRequest++
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        sharedFileUi = com.smallthingz.centeral.transfer.SharedFileActivity.attach(this, savedInstanceState)
        if (savedInstanceState == null) sharedFileUi.receive(intent)
        RustBridge.initialize(this)
        sharedFoldersController = com.smallthingz.centeral.sharedfolders.SharedFoldersController.get(application as CenteralApplication)
        sharedFoldersUi = com.smallthingz.centeral.sharedfolders.SharedFoldersActivity.attach(
            this, savedInstanceState, sharedFoldersController::destinationResult, sharedFoldersController::destinationAbandoned,
            sharedFoldersController::treeResult, sharedFoldersController::treeAbandoned,
            sharedFoldersController::sourceResult, sharedFoldersController::sourceAbandoned,
        )
        sharedFoldersPickerAttachment = sharedFoldersController.attachPicker(sharedFoldersUi::launch, sharedFoldersUi::launchTree, sharedFoldersUi::launchSource)
        val requests = (application as CenteralApplication).builtinRequests
        filesWorkspace = EmbeddedFilesController(this, savedInstanceState)
        builtinTunnels = ViewModelProvider(
            this,
            BuiltInTunnelModel.Factory(application, BuildConfig.BUILTIN_TUNNELS_APP_ID,
                BuiltInTunnelRequest { binding, requestJson ->
                    requests.tunnels(requestJson, binding.accountId, binding.accountGeneration, binding.providerGeneration)
                }),
        )[BuiltInTunnelModel::class.java]
        internetRouting = ViewModelProvider(this, InternetRoutingModel.Factory(application))[InternetRoutingModel::class.java]
        deviceMesh = ViewModelProvider(this, DeviceMeshModel.Factory(application))[DeviceMeshModel::class.java]
        if (intent.action == "com.smallthingz.centeral.network.OPEN" && internetRouting.claimInitialNavigation()) internetOpenRequest++
        CenteralBackgroundService.start(this)
        // Restoring an existing screen is not a fresh permission request opportunity.
        if (savedInstanceState == null && Build.VERSION.SDK_INT >= 33 && ContextCompat.checkSelfPermission(
                this,
                Manifest.permission.POST_NOTIFICATIONS,
            ) != PackageManager.PERMISSION_GRANTED
        ) {
            ActivityCompat.requestPermissions(
                this,
                arrayOf(Manifest.permission.POST_NOTIFICATIONS),
                1001,
            )
        }
        val debuggable = applicationInfo.flags and ApplicationInfo.FLAG_DEBUGGABLE != 0
        val preferences = getPreferences(Context.MODE_PRIVATE)
        val themePreference = ThemePreference(
            read = { preferences.getString("appearance_theme", null) },
            write = { preferences.edit().putString("appearance_theme", it).apply() },
        )
        val drafts = onboardingDrafts(this)
        val currentIdentity = ProcessAccountOperations.get(applicationContext).snapshot().identity
        drafts.observeAccount(currentIdentity?.authenticated, currentIdentity?.publicId)
        setContent {
            var themeMode by rememberSaveable { mutableStateOf(themePreference.load()) }
            CenteralTheme(themeMode) {
                androidx.compose.runtime.CompositionLocalProvider(
                    com.smallthingz.centeral.transfer.LocalSharedFileActivity provides sharedFileUi,
                    com.smallthingz.centeral.sharedfolders.LocalSharedFoldersHost provides sharedFoldersController.binding.value,
                    com.smallthingz.centeral.sharedfolders.LocalSharedFoldersController provides sharedFoldersController,
                    com.smallthingz.centeral.transfer.LocalFilesTabInputEpoch provides filesTabInputEpoch,
                ) {
                CenteralApp(
                    filesDir = filesDir.absolutePath,
                    drafts = drafts,
                    filesWorkspace = filesWorkspace,
                    builtinTunnels = builtinTunnels,
                    internetRouting = internetRouting,
                    deviceMesh = deviceMesh,
                    internetOpenRequest = internetOpenRequest,
                    themeMode = themeMode,
                    onThemeMode = { themePreference.save(it); themeMode = it },
                    debugInitialTab = if (debuggable && intent.action != Intent.ACTION_SEND && intent.action != Intent.ACTION_SEND_MULTIPLE) {
                        intent.getStringExtra("debug_tab")
                    } else {
                        null
                    },
                    debugConfirmLogout = debuggable && intent.action != Intent.ACTION_SEND && intent.action != Intent.ACTION_SEND_MULTIPLE &&
                        intent.getBooleanExtra("debug_confirm_logout", false),
                )
                }
            }
        }
    }
}

@Composable
internal fun CenteralTheme(mode: ThemeMode, content: @Composable () -> Unit) {
    val systemDark = androidx.compose.foundation.isSystemInDarkTheme()
    val dark = when (mode) {
        ThemeMode.System -> systemDark
        ThemeMode.Light -> false
        ThemeMode.Dark -> true
    }
    val colors = if (dark) darkColorScheme(
        primary = Color(0xFF76D3CC), onPrimary = Color(0xFF172D30),
        primaryContainer = Color(0xFF244944), onPrimaryContainer = Color(0xFFE7F0EF),
        secondaryContainer = Color(0xFF244944), onSecondaryContainer = Color(0xFFE7F0EF),
        background = Color(0xFF101B20), onBackground = Color(0xFFE7F0EF),
        surface = Color(0xFF17272C), onSurface = Color(0xFFE7F0EF),
        surfaceDim = Color(0xFF101B20), surfaceBright = Color(0xFF30464B),
        surfaceContainerLowest = Color(0xFF101B20), surfaceContainerLow = Color(0xFF17272C),
        surfaceContainer = Color(0xFF1D3036), surfaceContainerHigh = Color(0xFF1D3036),
        surfaceContainerHighest = Color(0xFF244944), surfaceVariant = Color(0xFF1D3036),
        surfaceTint = Color(0xFF76D3CC), onSurfaceVariant = Color(0xFFA3B9B7),
        inverseSurface = Color.White, inverseOnSurface = Color(0xFF172D30),
        inversePrimary = Color(0xFF087E82), outline = Color(0xFFA3B9B7), outlineVariant = Color(0xFF30464B),
    ) else lightColorScheme(
        primary = Color(0xFF087E82), onPrimary = Color.White,
        primaryContainer = Color(0xFFD9EFEC), onPrimaryContainer = Color(0xFF172D30),
        secondaryContainer = Color(0xFFD9EFEC), onSecondaryContainer = Color(0xFF172D30),
        background = Color(0xFFF4F6F5), onBackground = Color(0xFF172D30),
        surface = Color.White, onSurface = Color(0xFF172D30),
        surfaceDim = Color(0xFFD6E0DD), surfaceBright = Color.White,
        surfaceContainerLowest = Color.White, surfaceContainerLow = Color.White,
        surfaceContainer = Color(0xFFEDF2F0), surfaceContainerHigh = Color.White,
        surfaceContainerHighest = Color(0xFFEDF2F0), surfaceVariant = Color(0xFFEDF2F0),
        surfaceTint = Color(0xFF087E82), onSurfaceVariant = Color(0xFF526567),
        inverseSurface = Color(0xFF17272C), inverseOnSurface = Color(0xFFE7F0EF),
        inversePrimary = Color(0xFF76D3CC), outline = Color(0xFF526567), outlineVariant = Color(0xFFD6E0DD),
    )
    val activity = LocalActivity.current
    val view = LocalView.current
    SideEffect {
        activity?.window?.let { window ->
            applySystemBarAppearance(window, view, colors.background.toArgb(), dark)
        }
    }
    MaterialTheme(colorScheme = colors) {
        Surface(
            modifier = Modifier.fillMaxSize(),
            color = MaterialTheme.colorScheme.background,
            content = content,
        )
    }
}

@Composable
internal fun AccountWorkspaceColumn(content: @Composable ColumnScope.() -> Unit) {
    // Notices can precede the app bar or onboarding. Consume their shared top inset once.
    Column(Modifier.fillMaxSize().windowInsetsPadding(WindowInsets.safeDrawing.only(WindowInsetsSides.Top)), content = content)
}

@Composable
private fun CenteralApp(
    filesDir: String,
    drafts: OnboardingDrafts,
    filesWorkspace: EmbeddedFilesController,
    builtinTunnels: BuiltInTunnelModel,
    internetRouting: InternetRoutingModel,
    deviceMesh: DeviceMeshModel,
    internetOpenRequest: Long,
    themeMode: ThemeMode,
    onThemeMode: (ThemeMode) -> Unit,
    debugInitialTab: String? = null,
    debugConfirmLogout: Boolean = false,
) {
    val applicationContext = LocalContext.current.applicationContext
    val accountOwner = remember(filesDir) { ProcessAccountOperations.get(applicationContext) }
    val managedRemovalRecovery = remember(applicationContext) {
        (applicationContext as CenteralApplication).managedRemovalRecovery
    }
    var accountState by remember(accountOwner) { mutableStateOf(accountOwner.snapshot()) }
    val transferAccounts = remember(applicationContext) { TransferAccountCoordinator.get(applicationContext) }
    var transferTransition by remember(transferAccounts) { mutableStateOf(transferAccounts.snapshot()) }
    DisposableEffect(transferAccounts) {
        val subscription = transferAccounts.subscribe { transferTransition = it }
        onDispose { subscription.close() }
    }
    val combinedAccountOperation = accountState.operation ?: transferTransition.operation
    val combinedAccountBusy = combinedAccountOperation != null || transferTransition.cleanupPending ||
        accountState.dashboard.cleanupPending
    val combinedAccountError = listOfNotNull(accountState.error, transferTransition.error).distinct()
        .joinToString("\n").takeIf(String::isNotBlank)
    var savedTab by rememberSaveable { mutableStateOf(mobileDestination(debugInitialTab)) }
    val tab = savedTab.visibleDestination()
    LaunchedEffect(internetOpenRequest) {
        if (internetOpenRequest > 0) {
            savedTab = MobileTab.Tunnels
            internetRouting.selectInternet(true)
        }
    }
    // Only Join navigation is saved. Draft payloads stay in the Activity ViewModel.
    var joinOpen by rememberSaveable { mutableStateOf(false) }
    LaunchedEffect(accountState.identity?.authenticated) {
        if (accountState.identity?.authenticated == true) joinOpen = false
    }
    val lifecycle = (LocalContext.current.findActivity() as? ComponentActivity)?.lifecycle
    DisposableEffect(accountOwner, lifecycle) {
        val subscription = accountOwner.subscribe {
            drafts.observeAccount(it.identity?.authenticated, it.identity?.publicId)
            accountState = it
        }
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_START) accountOwner.reconcile()
        }
        lifecycle?.addObserver(observer)
        onDispose {
            lifecycle?.removeObserver(observer)
            subscription.close()
        }
    }

    fun runNative(kind: AccountOperation, operation: () -> String): Boolean {
        return transferAccounts.submit(kind) { parseIdentity(operation()) }
    }

    val currentAccount = accountState.identity?.takeIf { it.authenticated }?.publicId
    // Only the actual Folder sync subview is a foreground discovery admission.
    // This starts false until the restored Files pane reports what it displays.
    var folderSyncVisible by remember(currentAccount, accountState.accountGeneration) { mutableStateOf(false) }
    SideEffect {
        val binding = currentAccount?.takeIf { !combinedAccountBusy }?.let {
            BuiltInTunnelBinding(it, accountState.accountGeneration)
        }
        builtinTunnels.bind(binding)
        internetRouting.bind(binding)
        deviceMesh.bind(binding)
        managedRemovalRecovery.bind(accountState.identity?.takeIf { it.authenticated }, accountState.accountGeneration)
    }
    InternetConsentHost(internetRouting)
    DeviceMeshConsentHost(deviceMesh)
    AccountWorkspaceColumn {
        if (accountState.identity?.authenticated != true) {
            com.smallthingz.centeral.transfer.SharedFileLoggedOutNotice()
        }
        ConnectionCleanupNotice(transferTransition, onRetry = { transferAccounts.retryCleanup() })
        if (accountState.dashboard.cleanupPending) {
            Column(Modifier.fillMaxWidth().heightIn(max = 160.dp).verticalScroll(rememberScrollState()).padding(16.dp)) {
                Text(if (accountState.dashboard.cleanupRunning) "Finishing integration changes" else "Integration cleanup needs attention",
                    style = MaterialTheme.typography.titleMedium)
                Text("Finish the existing cleanup before changing accounts or starting another operation. Retrying does not remove the integration again.")
                accountState.dashboard.error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
                TextButton(
                    enabled = accountState.dashboard.canRetryCleanup,
                    onClick = { accountState.identity?.let { accountOwner.retryDashboardCleanup(it, accountState.accountGeneration) } },
                ) { Text(if (accountState.dashboard.cleanupRunning) "Finishing cleanup..." else "Retry cleanup") }
            }
        }
        Box(Modifier.weight(1f)) {
    EmbeddedFilesHost(
        filesWorkspace, currentAccount, accountState.accountGeneration,
        visible = currentAccount != null && tab == MobileTab.Files && folderSyncVisible,
        enabled = !combinedAccountBusy,
    ) { filesContent ->
        key(accountState.identity, accountState.sessionGeneration) {
            val current = accountState.identity
            when {
                current == null -> Box(Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
                    CircularProgressIndicator()
                }
                current.authenticated -> DashboardScreen(
                    identity = current,
                    tab = tab,
                    onTab = { savedTab = it.visibleDestination() },
                    builtinTunnels = builtinTunnels,
                    internetRouting = internetRouting,
                    deviceMesh = deviceMesh,
                    filesContent = filesContent,
                    onFolderSyncVisibilityChanged = { folderSyncVisible = it },
                    accountOwner = accountOwner,
                    accountGeneration = accountState.accountGeneration,
                    sessionGeneration = accountState.sessionGeneration,
                    accountRevision = accountState.revision,
                    dashboardRequest = accountState.dashboard,
                    accountOperationRunning = combinedAccountBusy,
                    error = combinedAccountError,
                    onClearError = { accountOwner.clearError(); transferAccounts.clearError() },
                    onLogout = { runNative(AccountOperation.Logout, RustBridge::nativeLogout) },
                    themeMode = themeMode,
                    onThemeMode = onThemeMode,
                    debugConfirmLogout = debugConfirmLogout,
                )
                else -> OnboardingScreen(
                    drafts = drafts,
                    accountOwner = accountOwner,
                    identity = current,
                    accountGeneration = accountState.accountGeneration,
                    error = combinedAccountError,
                    operation = combinedAccountOperation,
                    admissionBlocked = transferTransition.cleanupPending || accountState.dashboard.cleanupPending,
                    onClearError = { accountOwner.clearError(); transferAccounts.clearError() },
                    onRetryOpenAccount = { accountOwner.reconcile() },
                    onCreate = { runNative(AccountOperation.Create, RustBridge::nativeCreateAccount) },
                    onRestore = { secret -> runNative(AccountOperation.Restore) { RustBridge.nativeRestoreAccount(secret) } },
                    onOpenJoin = { drafts.openJoin(); joinOpen = true },
                )
            }
        }
    }
        }
    }
    // Register the scanner regardless of onboarding, bootstrap or dialog visibility.
    // Its ActivityResult key/consumer must exist when a recreated Activity receives it.
    DeviceScanDialog(
        drafts = drafts,
        accountOwner = accountOwner,
        identity = accountState.identity?.takeUnless { it.authenticated },
        accountGeneration = accountState.accountGeneration,
        open = joinOpen,
        allowJoin = accountState.identity?.authenticated != true && !transferTransition.cleanupPending &&
            !accountState.dashboard.cleanupPending,
        onDismiss = { drafts.closeJoin(); joinOpen = false },
        onJoin = { invite ->
            runNative(AccountOperation.Join) {
                RustBridge.nativeJoinDeviceInvite(invite, Build.MODEL.orEmpty(), "Android")
            }
        },
        externalError = combinedAccountError,
        waitingForApproval = combinedAccountOperation == AccountOperation.Join,
        operationRunning = combinedAccountBusy,
    )
}

@Composable
private fun rememberOnboardingCallbacks(
    accountOwner: AccountOperationOwner<Identity>,
    identity: Identity?,
    accountGeneration: Long,
    open: Boolean = true,
): OnboardingCallbacks<Identity> {
    val callbacks = remember(accountOwner, identity, accountGeneration, open) {
        OnboardingCallbacks(accountOwner, identity, accountGeneration)
    }
    DisposableEffect(callbacks) {
        onDispose { callbacks.close() }
    }
    return callbacks
}

@Composable
private fun OnboardingScreen(
    drafts: OnboardingDrafts,
    accountOwner: AccountOperationOwner<Identity>,
    identity: Identity,
    accountGeneration: Long,
    error: String?,
    operation: AccountOperation?,
    admissionBlocked: Boolean = false,
    onClearError: () -> Unit,
    onRetryOpenAccount: () -> Unit,
    onCreate: () -> Unit,
    onRestore: (String) -> Unit,
    onOpenJoin: () -> Unit,
) {
    val callbacks = rememberOnboardingCallbacks(accountOwner, identity, accountGeneration)
    val operationRunning = operation != null || admissionBlocked
    var retryOpeningVisible by rememberSaveable { mutableStateOf(error != null) }
    LaunchedEffect(error) {
        if (error != null) retryOpeningVisible = true
    }
    Box(
        Modifier.fillMaxSize().safeDrawingPadding().padding(24.dp),
        contentAlignment = Alignment.Center,
    ) {
        Column(Modifier.fillMaxWidth().verticalScroll(rememberScrollState()), horizontalAlignment = Alignment.CenterHorizontally) {
            CenteralMark(lineHeight = MaterialTheme.typography.displaySmall.lineHeight)
            Spacer(Modifier.height(18.dp))
            Text(stringResource(R.string.app_name), style = MaterialTheme.typography.headlineMedium)
            Text("One account. Every device.", color = MaterialTheme.colorScheme.onSurfaceVariant)
            Spacer(Modifier.height(36.dp))
            if (operationRunning) {
                Text(
                    when {
                        admissionBlocked && operation == null -> "Finishing connection cleanup…"
                        operation == AccountOperation.Join -> "Waiting for approval on an existing device"
                        operation == AccountOperation.Restore -> "Restoring account…"
                        operation == AccountOperation.Bootstrap -> "Checking account…"
                        else -> "Applying account change…"
                    },
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                Spacer(Modifier.height(12.dp))
            }
            Button(
                onClick = { if (callbacks.controls().submitEnabled) onCreate() },
                modifier = Modifier.fillMaxWidth(),
                enabled = !operationRunning,
            ) { Text(if (operationRunning) "Working…" else "Create account") }
            Spacer(Modifier.height(10.dp))
            OutlinedButton(onClick = {
                if (callbacks.controls().submitEnabled) { onClearError(); onOpenJoin() }
            }, enabled = !operationRunning, modifier = Modifier.fillMaxWidth()) {
                Text("Connect to a device")
            }
            TextButton(onClick = {
                if (callbacks.controls().submitEnabled) { onClearError(); drafts.openRestore() }
            }, enabled = !operationRunning) { Text("Restore with recovery key") }
            if (retryOpeningVisible) {
                TextButton(onClick = { if (callbacks.controls().submitEnabled) onRetryOpenAccount() }, enabled = !operationRunning) { Text("Retry opening account") }
            }
            Box(Modifier.semantics { liveRegion = LiveRegionMode.Polite }) {
                InlineError(error) { if (callbacks.controls().draftEnabled) onClearError() }
            }
        }
    }
    if (drafts.restoreOpen) RecoveryDialog(
        drafts = drafts,
        accountOwner = accountOwner,
        identity = identity,
        accountGeneration = accountGeneration,
        onDismiss = drafts::closeRestore,
        onRestore = onRestore,
        externalError = error,
        operation = operation,
        admissionBlocked = admissionBlocked,
    )
}

@Composable
private fun RecoveryDialog(
    drafts: OnboardingDrafts,
    accountOwner: AccountOperationOwner<Identity>,
    identity: Identity,
    accountGeneration: Long,
    onDismiss: () -> Unit,
    onRestore: (String) -> Unit,
    externalError: String? = null,
    operation: AccountOperation? = null,
    admissionBlocked: Boolean = false,
) {
    val callbacks = rememberOnboardingCallbacks(accountOwner, identity, accountGeneration)
    val operationRunning = operation != null || admissionBlocked
    val draftEnabled = callbacks.controls().draftEnabled
    SensitiveScreenGuard()
    var localError by remember { mutableStateOf<String?>(null) }
    AlertDialog(
        onDismissRequest = { if (callbacks.controls().draftEnabled) onDismiss() },
        icon = { Text("◆") },
        title = { Text("Restore account") },
        text = {
            val focusManager = LocalFocusManager.current
            Column(Modifier.verticalScroll(rememberScrollState())) {
                OutlinedTextField(
                    value = drafts.recoveryKey,
                    enabled = draftEnabled,
                    onValueChange = {
                        if (callbacks.controls().draftEnabled) { drafts.editRecoveryKey(it); localError = null }
                    },
                    label = { Text("Recovery key") },
                    isError = localError != null || externalError != null,
                    supportingText = { (localError ?: externalError)?.let { Text(it) } },
                    visualTransformation = PasswordVisualTransformation(),
                    keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Password),
                    minLines = 2,
                    modifier = Modifier.onPreviewKeyEvent { event ->
                        if (event.type == KeyEventType.KeyDown && event.key == Key.Tab &&
                            !event.isCtrlPressed && !event.isAltPressed && !event.isMetaPressed
                        ) {
                            // Tab navigates this form without changing the masked recovery draft.
                            focusManager.moveFocus(
                                if (event.isShiftPressed) FocusDirection.Previous else FocusDirection.Next,
                            )
                            true
                        } else false
                    },
                )
            }
        },
        confirmButton = {
            Button(enabled = !operationRunning, onClick = {
                if (callbacks.controls().submitEnabled) {
                    val secret = drafts.recoveryKey
                    if (secret.length != 64 || secret.any { it !in "0123456789abcdefABCDEF" }) localError = "Enter the 64-character hexadecimal key"
                    else onRestore(secret)
                }
            }) { Text(if (operation == AccountOperation.Restore) "Restoring…" else "Restore") }
        },
        dismissButton = { TextButton(onClick = { if (callbacks.controls().draftEnabled) onDismiss() }, enabled = draftEnabled) { Text("Cancel") } },
    )
}

@Composable
private fun DeviceScanDialog(
    drafts: OnboardingDrafts,
    accountOwner: AccountOperationOwner<Identity>,
    identity: Identity?,
    accountGeneration: Long,
    open: Boolean,
    allowJoin: Boolean,
    onDismiss: () -> Unit,
    onJoin: (String) -> Unit,
    externalError: String? = null,
    waitingForApproval: Boolean = false,
    operationRunning: Boolean = waitingForApproval,
) {
    val callbacks = rememberOnboardingCallbacks(accountOwner, identity, accountGeneration, open)
    val draftEnabled = callbacks.controls().draftEnabled
    var error by remember { mutableStateOf<String?>(null) }
    var cameraSettingsRequired by rememberSaveable { mutableStateOf(false) }
    // Nonsecret tickets survive Activity recreation; a later account operation
    // must not make an old launcher result current again.
    var scannerGeneration by rememberSaveable { mutableStateOf<Long?>(null) }
    var settingsGeneration by rememberSaveable { mutableStateOf<Long?>(null) }
    val context = LocalContext.current
    val cameraSettings = rememberLauncherForActivityResult(ActivityResultContracts.StartActivityForResult()) {
        val launchedGeneration = settingsGeneration
        settingsGeneration = null
        if (!open || !allowJoin || !callbacks.acceptsResult(launchedGeneration)) return@rememberLauncherForActivityResult
        cameraSettingsRequired = ContextCompat.checkSelfPermission(
            context, Manifest.permission.CAMERA,
        ) != PackageManager.PERMISSION_GRANTED
        error = if (cameraSettingsRequired) {
            "Camera access is still off. Allow Camera in settings or enter the pairing code."
        } else null
    }
    val scanner = rememberLauncherForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
        val launchedGeneration = scannerGeneration
        scannerGeneration = null
        if (!open || !allowJoin || !callbacks.acceptsResult(launchedGeneration)) return@rememberLauncherForActivityResult
        val contents = result.data?.getStringExtra(QrScannerActivity.EXTRA_RESULT)
        if (contents.isNullOrBlank()) {
            result.data?.getStringExtra(QrScannerActivity.EXTRA_ERROR)?.let {
                error = it
                cameraSettingsRequired = result.data?.getBooleanExtra(
                    QrScannerActivity.EXTRA_CAMERA_SETTINGS_REQUIRED, false,
                ) == true
            }
        } else {
            drafts.editInvite(contents, fromScanner = true)
            error = null
            cameraSettingsRequired = false
        }
    }
    LaunchedEffect(open, allowJoin) {
        if (!open || !allowJoin) {
            scannerGeneration = null
            settingsGeneration = null
            drafts.closeJoin()
            error = null
            cameraSettingsRequired = false
        }
    }
    if (!open || !allowJoin) return
    fun dismiss() {
        if (callbacks.controls().draftEnabled) {
            scannerGeneration = null
            settingsGeneration = null
            onDismiss()
        }
    }
    val manualInviteFocus = remember { FocusRequester() }
    var focusManualInvite by remember { mutableStateOf(false) }
    SensitiveScreenGuard()
    AlertDialog(
        onDismissRequest = ::dismiss,
        icon = { Text("▦") },
        title = { Text("Connect device") },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState())) {
                Button(
                    enabled = !operationRunning && scannerGeneration == null && settingsGeneration == null,
                    onClick = {
                        if (callbacks.controls().draftEnabled && scannerGeneration == null && settingsGeneration == null) launchCameraRecovery(
                            settingsRequired = cameraSettingsRequired,
                            hasPermission = {
                                ContextCompat.checkSelfPermission(context, Manifest.permission.CAMERA) ==
                                    PackageManager.PERMISSION_GRANTED
                            },
                            launchScanner = {
                                scannerGeneration = accountGeneration
                                scanner.launch(Intent(context, QrScannerActivity::class.java))
                            },
                            launchSettings = {
                                settingsGeneration = accountGeneration
                                cameraSettings.launch(
                                    Intent(
                                        Settings.ACTION_APPLICATION_DETAILS_SETTINGS,
                                        Uri.fromParts("package", context.packageName, null),
                                    ),
                                )
                            },
                        )?.let {
                            scannerGeneration = null
                            settingsGeneration = null
                            error = it
                        }
                    },
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Text(
                        if (cameraSettingsRequired) "Camera settings"
                        else if (drafts.scanned) "Scan another QR code" else "Scan QR code",
                    )
                }
                Spacer(Modifier.height(12.dp))
                if (drafts.scanned) {
                    Text("Pairing details ready")
                    (error ?: externalError)?.let { message ->
                        Text(
                            message,
                            color = MaterialTheme.colorScheme.error,
                            modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
                        )
                    }
                    TextButton(
                        enabled = draftEnabled,
                        onClick = {
                            if (callbacks.controls().draftEnabled) {
                                drafts.editInvite("")
                                error = null
                                focusManualInvite = true
                            }
                        },
                    ) { Text("Enter a code instead") }
                } else {
                    OutlinedTextField(
                        value = drafts.invite,
                        enabled = draftEnabled,
                        onValueChange = {
                            if (callbacks.controls().draftEnabled) { drafts.editInvite(it); error = null }
                        },
                        label = { Text("Pairing code") },
                        placeholder = { Text("CNT-XXXX-XXXX-XXXX-XXXX-XXXX") },
                        isError = error != null || externalError != null,
                        supportingText = { (error ?: externalError)?.let { Text(it) } },
                        singleLine = true,
                        modifier = Modifier.focusRequester(manualInviteFocus),
                    )
                    LaunchedEffect(focusManualInvite, draftEnabled) {
                        if (focusManualInvite && draftEnabled && callbacks.controls().draftEnabled) {
                            manualInviteFocus.requestFocus()
                            focusManualInvite = false
                        }
                    }
                }
                if (waitingForApproval) {
                    Spacer(Modifier.height(12.dp))
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        CircularProgressIndicator(Modifier.size(20.dp), strokeWidth = 2.dp)
                        Spacer(Modifier.width(10.dp))
                        Text("Waiting for approval on an existing device")
                    }
                }
            }
        },
        confirmButton = {
            Button(enabled = !operationRunning, onClick = {
                if (callbacks.controls().submitEnabled) {
                    val invite = drafts.invite
                    if (invite.isBlank()) error = "Scan or enter an invite" else onJoin(invite)
                }
            }) { Text(if (waitingForApproval) "Waiting…" else if (operationRunning) "Checking…" else "Request access") }
        },
        dismissButton = { TextButton(onClick = ::dismiss, enabled = draftEnabled) { Text("Cancel") } },
    )
}


private fun checkedProviderRequest(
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

private const val DEVICE_RENAME_UNKNOWN =
    "Could not confirm the rename. Close this dialog and check the current device name before trying again."

private data class DeviceRenameEditor(
    val target: DeviceRenameTarget,
    val draft: String = target.name,
    val error: String? = null,
    val submitting: Boolean = false,
    val unknown: Boolean = false,
)

private val deviceRenameEditorSaver = listSaver<DeviceRenameEditor?, Any>(
    save = { editor -> editor?.let {
        listOf(it.target.accountId, it.target.deviceId, it.target.name, it.draft,
            it.error.orEmpty(), it.unknown || it.submitting)
    }.orEmpty() },
    restore = {
        // A restored editor does not own a receipt and must never replay an in-flight save.
        val unknown = it[5] as Boolean
        DeviceRenameEditor(
            target = DeviceRenameTarget(it[0] as String, it[1] as String, it[2] as String),
            draft = it[3] as String,
            error = if (unknown) DEVICE_RENAME_UNKNOWN else (it[4] as String).ifEmpty { null },
            unknown = unknown,
        )
    },
)

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun DashboardScreen(
    identity: Identity,
    tab: MobileTab,
    onTab: (MobileTab) -> Unit,
    builtinTunnels: BuiltInTunnelModel,
    internetRouting: InternetRoutingModel,
    deviceMesh: DeviceMeshModel,
    filesContent: @Composable ((@Composable () -> Unit)?) -> Unit,
    accountOwner: AccountOperationOwner<Identity>,
    accountGeneration: Long,
    sessionGeneration: Long,
    accountRevision: Long,
    dashboardRequest: DashboardRequestState,
    accountOperationRunning: Boolean,
    error: String?,
    onClearError: () -> Unit,
    onLogout: () -> Boolean,
    themeMode: ThemeMode,
    onThemeMode: (ThemeMode) -> Unit,
    debugConfirmLogout: Boolean = false,
    onFolderSyncVisibilityChanged: (Boolean) -> Unit = {},
) {
    val clipboard = LocalClipboard.current
    val application = LocalContext.current.applicationContext as CenteralApplication
    val managedAppRemoval = remember(application) {
        com.smallthingz.centeral.managedsync.ManagedAppRemoval.create(application)
    }
    val managedRemovalRecovery = application.managedRemovalRecovery
    val removalRecovery by managedRemovalRecovery.state.collectAsState()
    val recoveryOwned = removalRecovery.owner?.accountId == identity.publicId &&
        removalRecovery.owner?.accountGeneration == accountGeneration
    val removalReady = recoveryOwned && removalRecovery.allowsNewRemoval
    var recoveryAdmissionError by remember(identity.publicId, accountGeneration) { mutableStateOf<String?>(null) }
    val showRemovalRecovery = recoveryOwned && (removalRecovery.scanning || removalRecovery.rows.isNotEmpty() ||
        removalRecovery.active != null || removalRecovery.error != null)
    var managedAppFilter by rememberSaveable(identity.publicId, accountGeneration) { mutableStateOf<String?>(null) }
    var requestedFilesPane by rememberSaveable(identity.publicId, accountGeneration) {
        mutableStateOf<com.smallthingz.centeral.transfer.FilesPane?>(null)
    }
    var requestedIncomingReview by remember(identity.publicId, accountGeneration, sessionGeneration) {
        mutableStateOf<IncomingFileReview?>(null)
    }
    val activeTab by rememberUpdatedState(tab)
    LaunchedEffect(tab) {
        if (tab != MobileTab.Files) requestedIncomingReview = null
    }
    var requestedSendDevice by rememberSaveable(identity.publicId, accountGeneration, sessionGeneration,
        stateSaver = com.smallthingz.centeral.transfer.deviceSendSelectionSaver) {
        mutableStateOf<com.smallthingz.centeral.transfer.DeviceSendSelection?>(null)
    }
    var managedFoldersOwner by remember(identity.publicId, accountGeneration) {
        mutableStateOf<com.smallthingz.centeral.managedsync.ManagedFoldersOwner?>(null)
    }
    var managedOwnerError by remember(identity.publicId, accountGeneration) { mutableStateOf<String?>(null) }
    var managedOwnerRefresh by remember { mutableStateOf(0L) }
    var accountSearch by key(identity.publicId, sessionGeneration) {
        rememberSaveable { mutableStateOf("") }
    }
    var deviceSearch by key(identity.publicId, sessionGeneration) {
        rememberSaveable { mutableStateOf("") }
    }
    var renameEditor by key(identity.publicId, accountGeneration, sessionGeneration) {
        rememberSaveable(stateSaver = deviceRenameEditorSaver) { mutableStateOf<DeviceRenameEditor?>(null) }
    }
    var snapshot by remember { mutableStateOf<DashboardSnapshot<JSONObject>?>(null) }
    var secretOpen by remember { mutableStateOf(false) }
    LaunchedEffect(accountOperationRunning) {
        if (accountOperationRunning) secretOpen = false
    }
    val dashboardUi = remember(accountOwner, identity, accountGeneration) { Any() }
    val recoveryDisclosureOwner = removalRecovery.owner
    var recoveryDetailsOpen by remember(identity.publicId, accountGeneration, sessionGeneration,
        dashboardUi, recoveryDisclosureOwner) { mutableStateOf(false) }
    LaunchedEffect(showRemovalRecovery) {
        if (!showRemovalRecovery) recoveryDetailsOpen = false
    }
    fun recoveryContextCurrent(): Boolean {
        val current = accountOwner.snapshot()
        return recoveryDisclosureOwner != null && current.identity == identity &&
            current.accountGeneration == accountGeneration && current.sessionGeneration == sessionGeneration &&
            managedRemovalRecovery.state.value.owner == recoveryDisclosureOwner
    }
    val deviceLiveStatus = remember(accountOwner, identity, accountGeneration, dashboardUi) {
        DeviceLiveStatusModel(ProviderDeviceLiveStatusReader(accountOwner))
    }
    val deviceLiveState by deviceLiveStatus.state.collectAsState()
    DisposableEffect(deviceLiveStatus) {
        onDispose { deviceLiveStatus.close() }
    }
    var responseAdmissionError by remember(accountOwner, identity, accountGeneration, dashboardUi) {
        mutableStateOf<String?>(null)
    }
    DisposableEffect(accountOwner, identity, accountGeneration, dashboardUi) {
        accountOwner.attachDashboardUi(dashboardUi, identity, accountGeneration)
        onDispose { accountOwner.detachDashboardUi(dashboardUi) }
    }
    val groupDeleteController = remember(accountOwner, identity, accountGeneration, dashboardUi) {
        GroupDeleteConfirmationController(identity.publicId, accountGeneration, dashboardUi)
    }
    var groupDeleteConfirmation by remember(groupDeleteController) {
        mutableStateOf<GroupDeleteConfirmationState?>(null, androidx.compose.runtime.referentialEqualityPolicy())
    }
    DisposableEffect(groupDeleteController) {
        onDispose { groupDeleteController.invalidate() }
    }
    LaunchedEffect(groupDeleteController, accountRevision, groupDeleteConfirmation?.submitting) {
        val owned = accountOwner.snapshot()
        groupDeleteController.observe(
            owned.identity?.publicId,
            owned.accountGeneration,
            dashboardUi,
            owned.dashboard.operation != null,
            owned.dashboard.error,
        )
        groupDeleteConfirmation = groupDeleteController.snapshot()
    }
    val connectionRemoveController = remember(accountOwner, identity, accountGeneration, dashboardUi) {
        ConnectionRemoveConfirmationController(identity.publicId, accountGeneration, dashboardUi)
    }
    var connectionRemoveConfirmation by remember(connectionRemoveController) {
        mutableStateOf<ConnectionRemoveConfirmationState?>(null, androidx.compose.runtime.referentialEqualityPolicy())
    }
    DisposableEffect(connectionRemoveController) {
        onDispose { connectionRemoveController.invalidate() }
    }
    LaunchedEffect(connectionRemoveController, accountRevision, connectionRemoveConfirmation?.submitting) {
        val owned = accountOwner.snapshot()
        connectionRemoveController.observe(
            owned.identity?.publicId,
            owned.accountGeneration,
            dashboardUi,
            owned.dashboard.operation != null,
            owned.dashboard.error,
        )
        connectionRemoveConfirmation = connectionRemoveController.snapshot()
    }
    val deviceRevokeController = remember(accountOwner, identity, accountGeneration, dashboardUi) {
        DeviceRevokeConfirmationController(identity.publicId, accountGeneration, dashboardUi)
    }
    var deviceRevokeConfirmation by remember(deviceRevokeController) {
        mutableStateOf<DeviceRevokeConfirmationState?>(null, androidx.compose.runtime.referentialEqualityPolicy())
    }
    DisposableEffect(deviceRevokeController) {
        onDispose { deviceRevokeController.invalidate() }
    }
    LaunchedEffect(deviceRevokeController, accountRevision, deviceRevokeConfirmation?.submitting) {
        val owned = accountOwner.snapshot()
        deviceRevokeController.observe(
            owned.identity?.publicId,
            owned.accountGeneration,
            dashboardUi,
            owned.dashboard.operation != null,
            owned.dashboard.error,
        )
        deviceRevokeConfirmation = deviceRevokeController.snapshot()
    }
    val appRemoveController = remember(accountOwner, identity, accountGeneration, dashboardUi) {
        AppRemoveConfirmationController(identity.publicId, accountGeneration, dashboardUi)
    }
    var appRemoveConfirmation by remember(appRemoveController) {
        mutableStateOf<AppRemoveConfirmationState?>(null, androidx.compose.runtime.referentialEqualityPolicy())
    }
    val appRemovalReviewGate = remember(appRemoveController) {
        com.smallthingz.centeral.managedsync.AppRemovalReviewGate()
    }
    var appRemovalReviewLoad by remember(appRemoveController) {
        mutableStateOf<Pair<Any, AppRemoveTarget>?>(null)
    }
    var appRemovalReviewError by remember(appRemoveController) { mutableStateOf<String?>(null) }
    var reviewedAppRemoval by remember(appRemoveController) {
        mutableStateOf<com.smallthingz.centeral.managedsync.AppRemovalReview?>(null)
    }
    DisposableEffect(appRemoveController, appRemovalReviewGate) {
        onDispose {
            appRemovalReviewGate.invalidate()
            appRemoveController.invalidate()
        }
    }
    LaunchedEffect(appRemoveController, accountRevision, appRemoveConfirmation?.submitting) {
        val owned = accountOwner.snapshot()
        appRemoveController.observe(
            owned.identity?.publicId,
            owned.accountGeneration,
            dashboardUi,
            owned.dashboard.operation != null,
            owned.dashboard.error,
        )
        appRemoveConfirmation = appRemoveController.snapshot()
    }
    val invitePayload = if (dashboardRequest.inviteAvailable) accountOwner.dashboardInvite(dashboardUi) else null
    val localError = dashboardRequest.error
    var refreshError by remember { mutableStateOf<String?>(null) }
    val dashboardRunning = dashboardRequest.operation != null
    val operationRunning = dashboardRunning || accountOperationRunning
    var connectOpen by key(identity.publicId, accountGeneration) {
        rememberSaveable { mutableStateOf(false) }
    }
    val openConnect: () -> Unit = {
        accountOwner.clearDashboardFeedback()
        connectOpen = true
    }
    val connectionStatus = when {
        dashboardRequest.inviteDiscarded -> "Invitation created. Open Add device for a new QR code."
        dashboardRequest.connectionSent && (tab == MobileTab.Overview || tab == MobileTab.People) ->
            "Connection request processed"
        else -> null
    }
    LaunchedEffect(dashboardRequest.connectionSent) {
        if (dashboardRequest.connectionSent) connectOpen = false
    }
    val scope = rememberCoroutineScope()
    val lifecycle = (LocalContext.current.findActivity() as? ComponentActivity)?.lifecycle
    var foreground by remember(lifecycle) {
        mutableStateOf(lifecycle?.currentState?.isAtLeast(Lifecycle.State.STARTED) != false)
    }
    var devicesForeground by remember(lifecycle) {
        mutableStateOf(lifecycle?.currentState?.isAtLeast(Lifecycle.State.RESUMED) == true)
    }
    DisposableEffect(lifecycle) {
        val observer = LifecycleEventObserver { owner, _ ->
            foreground = owner.lifecycle.currentState.isAtLeast(Lifecycle.State.STARTED)
            devicesForeground = owner.lifecycle.currentState.isAtLeast(Lifecycle.State.RESUMED)
        }
        lifecycle?.addObserver(observer)
        onDispose { lifecycle?.removeObserver(observer) }
    }

    val devicesLiveActive = devicesForeground && tab == MobileTab.Overview && !operationRunning
    val transferRuntime = remember(application) { FileTransferRuntime.get(application) }
    val sharedFileUi = LocalSharedFileActivity.current
    val dashboardView = LocalView.current
    val sharedDraft = if (devicesLiveActive && sharedFileUi != null) sharedFileSnapshot(sharedFileUi) else null
    val incomingReview = rememberIncomingFileReview(transferRuntime, identity.publicId, accountGeneration, devicesLiveActive)
    fun draftAllowsIncomingReview(): Boolean {
        val draft = sharedFileUi?.let { it.inbox.snapshot(it.owner) }
        return draft?.busy != true && draft?.slot == null && draft?.cleanupPending != true
    }
    fun currentIncomingReview(): IncomingFileReview? {
        if (!devicesForeground || !dashboardView.hasWindowFocus() || activeTab != MobileTab.Overview || requestedFilesPane != null ||
            !draftAllowsIncomingReview() ||
            !accountOwner.requestResponsesReady(identity, dashboardUi, snapshot)) return null
        return transferRuntime.incomingReview(identity.publicId, accountGeneration)
    }
    DisposableEffect(deviceLiveStatus, devicesLiveActive) {
        deviceLiveStatus.bind(if (devicesLiveActive) BuiltInTunnelBinding(identity.publicId, accountGeneration) else null)
        onDispose { deviceLiveStatus.bind(null) }
    }
    LaunchedEffect(deviceLiveStatus, devicesLiveActive) {
        if (devicesLiveActive) while (true) {
            deviceLiveStatus.refresh()
            repeat(8) {
                kotlinx.coroutines.delay(250)
                deviceLiveStatus.expire()
            }
        }
    }

    LaunchedEffect(identity.publicId, accountGeneration, tab, foreground, managedOwnerRefresh) {
        if (tab == MobileTab.Files && foreground) {
            managedOwnerError = null
            try {
                val provider = withContext(Dispatchers.IO) {
                    application.builtinRequests.syncTransport().forAccount(identity.publicId, accountGeneration).providerGeneration
                }
                managedFoldersOwner = com.smallthingz.centeral.managedsync.ManagedFoldersOwner(
                    identity.publicId, accountGeneration, checkNotNull(provider),
                )
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (failure: Exception) {
                managedFoldersOwner = null
                managedOwnerError = failure.message ?: "The current account could not be verified."
            }
        }
    }

    suspend fun refresh() {
        accountOwner.readDashboardSnapshot(identity, dashboardUi, JSONObject::incomingRequestRows) {
            JSONObject(RustBridge.nativeSnapshot())
        }?.let { result ->
            snapshot = result.getOrThrow()
            refreshError = null
        }
    }

    fun mutate(appId: String = PROVIDER_APP_ID, request: JSONObject): Boolean {
        val kind = if (request.optString("operation") == "connect") DashboardRequest.Connect else DashboardRequest.Mutation
        return accountOwner.submitDashboard(identity, dashboardUi, kind) {
            checkedProviderRequest(appId, request)
            null
        }
    }

    fun applyPermission(command: GroupPermissionCommand): Boolean =
        accountOwner.submitDashboard(identity, dashboardUi, DashboardRequest.Mutation) {
            val fresh = JSONObject(RustBridge.nativeSnapshot())
            command.validationError(fresh)?.let { throw IllegalStateException(it) }
            checkedProviderRequest(command.appId(PROVIDER_APP_ID), command.request())
            null
        }

    fun createPermissionGroup(name: String): Boolean =
        accountOwner.submitDashboard(identity, dashboardUi, DashboardRequest.Mutation) {
            val fresh = JSONObject(RustBridge.nativeSnapshot())
            check(fresh.optString("local_public_key").equals(identity.publicId, ignoreCase = true)) {
                "The account changed before group creation. Check the current group list."
            }
            checkedProviderRequest(PROVIDER_APP_ID, JSONObject().apply {
                put("operation", "create_group")
                put("name", name)
            }, expectedResult = "group")
            null
        }

    fun respond(displayed: DashboardSnapshot<JSONObject>, kind: IncomingRequestKind, id: String, accept: Boolean) {
        val admitted = accountOwner.submitRequestResponse(identity, dashboardUi, displayed, kind, id) {
            checkedProviderRequest(PROVIDER_APP_ID, JSONObject().apply {
                put("operation", when (kind) {
                    IncomingRequestKind.Connection -> "respond_to_connection"
                    IncomingRequestKind.DevicePairing -> "respond_to_device_pairing"
                })
                put("request_id", id)
                put("accept", accept)
            })
            null
        }
        responseAdmissionError = if (admitted) null else
            "This response was not sent. Requests changed or the account is busy. Wait for the list to refresh, then try again."
    }

    LaunchedEffect(accountOwner, dashboardUi, foreground) {
        if (!foreground) return@LaunchedEffect
        while (true) {
            nativeResult { refresh() }.onFailure { refreshError = it.message ?: "Provider unavailable" }
            kotlinx.coroutines.delay(1_000)
        }
    }

    Column(Modifier.fillMaxSize()) {
        com.smallthingz.centeral.transfer.SharedFileReviewHost(
            accountId = identity.publicId,
            accountGeneration = accountGeneration,
            enabled = !operationRunning && !accountOperationRunning,
            accountName = { account ->
                if (account == identity.publicId) "Your account" else
                    snapshot?.value?.array("people")?.singleOrNull { it.optString("public_key") == account }
                        ?.connectionDisplayName() ?: "Connected account"
            },
            deviceName = { recipient ->
                if (recipient.accountId == identity.publicId)
                    snapshot?.value?.array("devices")?.singleOrNull { it.optString("id") == recipient.deviceId }
                        ?.optString("name").orEmpty()
                else "Connected device"
            },
            onOpenSend = {
                requestedFilesPane = com.smallthingz.centeral.transfer.FilesPane.SendFiles
                onTab(MobileTab.Files)
            },
        )
        Box(Modifier.weight(1f)) {
    WorkspaceChrome(
        destination = tab,
        onSelect = onTab,
        accountId = identity.publicId,
        progress = if (!operationRunning) null
            else if (dashboardRunning) "Applying change…" else "Updating account…",
    ) { padding ->
        // Keep every tab's position through tab changes and Activity recreation.
        val pageScrollStates = mobileDestinations.associateWith { page ->
            key(page) { rememberScrollState() }
        }
        val pageScroll = pageScrollStates.getValue(tab)
        BoxWithConstraints(
            Modifier.padding(padding).consumeWindowInsets(padding).imePadding()
                .padding(horizontal = 16.dp).fillMaxSize(),
        ) {
            val feedbackMaxHeight = maxHeight / 3
            val displayed = snapshot
            @Composable
            fun RemovalRecoveryNotice() {
                Surface(Modifier.fillMaxWidth().padding(bottom = 8.dp),
                    shape = MaterialTheme.shapes.medium, color = MaterialTheme.colorScheme.surfaceContainerHigh) {
                    TextButton(onClick = { if (recoveryContextCurrent()) recoveryDetailsOpen = true },
                        modifier = Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 4.dp)
                            .heightIn(min = 48.dp).semantics {
                                liveRegion = LiveRegionMode.Polite
                                stateDescription = when {
                                    removalRecovery.scanning -> "Checking cleanup"
                                    removalRecovery.active != null -> "Checking saved cleanup"
                                    else -> "Cleanup needs review"
                                }
                            }) {
                        Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                            if (removalRecovery.scanning || removalRecovery.active != null)
                                CircularProgressIndicator(Modifier.size(16.dp), strokeWidth = 2.dp)
                            Text("Review cleanup", Modifier.weight(1f))
                        }
                    }
                }
            }
            if (showRemovalRecovery && recoveryDetailsOpen) AlertDialog(
                onDismissRequest = { recoveryDetailsOpen = false },
                title = { Text("Integration cleanup") },
                text = {
                    Column(Modifier.verticalScroll(rememberScrollState()),
                        verticalArrangement = Arrangement.spacedBy(8.dp)) {
                        Text(when {
                            removalRecovery.scanning -> "Checking unfinished integration removals"
                            removalRecovery.active != null -> "Checking saved removal"
                            else -> "Integration cleanup needs attention"
                        }, style = MaterialTheme.typography.titleSmall)
                        Text("These are saved removal requests. Checking them does not remove an integration again.")
                        removalRecovery.error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
                        removalRecovery.rows.forEach { row ->
                            key(row.id) {
                                Text(row.displayName.ifBlank { row.appId })
                                Text(row.appId, style = MaterialTheme.typography.bodySmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant)
                                TextButton(
                                    enabled = !operationRunning && !removalRecovery.scanning && removalRecovery.active == null,
                                    onClick = {
                                        if (recoveryContextCurrent() && !managedRemovalRecovery.recover(dashboardUi, row)) {
                                            recoveryAdmissionError = "Cleanup was not started. Finish any current account change, then retry."
                                        }
                                    },
                                ) { Text("Retry cleanup") }
                            }
                        }
                        InlineError(recoveryAdmissionError) { recoveryAdmissionError = null }
                    }
                },
                confirmButton = {
                    TextButton(
                        modifier = Modifier.heightIn(min = 48.dp),
                        enabled = !operationRunning && !removalRecovery.scanning && removalRecovery.active == null,
                        onClick = {
                            if (recoveryContextCurrent()) {
                                recoveryAdmissionError = null
                                managedRemovalRecovery.refresh()
                            }
                        },
                    ) { Text("Check again") }
                },
                dismissButton = {
                    TextButton(onClick = { recoveryDetailsOpen = false },
                        modifier = Modifier.heightIn(min = 48.dp)) { Text("Close") }
                }
            )
            if (displayed == null) {
                // The temporary loading page must not clamp a restored tab's position.
                val loadingScroll = rememberScrollState()
                Column(Modifier.fillMaxSize()) {
                    if (showRemovalRecovery) {
                        RemovalRecoveryNotice()
                    }
                    Box(Modifier.weight(1f).fillMaxWidth().verticalScroll(loadingScroll), contentAlignment = Alignment.Center) {
                        Column(horizontalAlignment = Alignment.CenterHorizontally) {
                            if (refreshError == null) CircularProgressIndicator()
                            else Text(refreshError.orEmpty(), color = MaterialTheme.colorScheme.error)
                            Text("Loading provider data…", color = MaterialTheme.colorScheme.onSurfaceVariant)
                        }
                    }
                }
            } else {
                val current = displayed.value
                val responsesEnabled = !operationRunning &&
                    accountOwner.requestResponsesReady(identity, dashboardUi, displayed)
                Column(Modifier.fillMaxSize()) {
                    if (showRemovalRecovery) RemovalRecoveryNotice()
                    if (error != null || localError != null || refreshError != null || responseAdmissionError != null || connectionStatus != null) {
                        val feedbackScroll = key(error, localError, refreshError, responseAdmissionError, connectionStatus) { rememberScrollState() }
                        Column(
                            Modifier.fillMaxWidth().heightIn(max = feedbackMaxHeight)
                                .verticalScroll(feedbackScroll).focusable()
                                .semantics { liveRegion = LiveRegionMode.Polite },
                        ) {
                            InlineError(responseAdmissionError) { responseAdmissionError = null }
                            InlineError(error, onClearError)
                            InlineError(localError, accountOwner::clearDashboardError)
                            InlineError(refreshError) { refreshError = null }
                            connectionStatus?.let { Text(it, color = MaterialTheme.colorScheme.primary) }
                        }
                    }
                    Column(
                        Modifier.weight(1f).fillMaxWidth().then(
                            if (tab in setOf(MobileTab.Tunnels, MobileTab.Files)) Modifier
                            else Modifier.verticalScroll(pageScroll),
                        ),
                        verticalArrangement = Arrangement.spacedBy(
                            if (tab == MobileTab.Overview || tab == MobileTab.People) 8.dp else 12.dp,
                        ),
                    ) {
                        if (tab == MobileTab.Overview && incomingReview != null && requestedFilesPane == null &&
                            sharedDraft?.busy != true && sharedDraft?.slot == null && sharedDraft?.cleanupPending != true && responsesEnabled) {
                            ReviewIncomingFilesButton(incomingReview, ::currentIncomingReview) { review ->
                                requestedIncomingReview = review
                                requestedFilesPane = com.smallthingz.centeral.transfer.FilesPane.SendFiles
                                onTab(MobileTab.Files)
                            }
                        }
                        when (tab) {
                            MobileTab.Overview -> OverviewPage(
                                current,
                                deviceMesh = deviceMesh,
                                meshBinding = BuiltInTunnelBinding(identity.publicId, accountGeneration),
                                liveStatus = if (devicesLiveActive) deviceLiveState else DeviceLiveStatusState(),
                                search = deviceSearch,
                                onSearchChange = { deviceSearch = it },
                                mutationsEnabled = !operationRunning,
                                responsesEnabled = responsesEnabled,
                                inventoryCurrent = responsesEnabled && refreshError == null &&
                                    current.optString("local_public_key").equals(identity.publicId, ignoreCase = true),
                                renameDeviceId = renameEditor?.target?.deviceId,
                                onNavigate = onTab,
                                onSendFiles = { deviceId ->
                                    val transfer = com.smallthingz.centeral.transfer.FileTransferRuntime.get(application).snapshot()
                                    val selected = if (!operationRunning && !transfer.retiring && !transfer.attaching &&
                                        accountOwner.requestResponsesReady(identity, dashboardUi, displayed))
                                        com.smallthingz.centeral.transfer.ownDeviceSendSelection(current, transfer.transfer?.owner,
                                            identity.publicId, accountGeneration, deviceId) else null
                                    if (selected == null) {
                                        responseAdmissionError = "This device or file sending is not ready. Refresh Devices before trying again."
                                    } else {
                                        requestedSendDevice = selected
                                        requestedFilesPane = com.smallthingz.centeral.transfer.FilesPane.SendFiles
                                        onTab(MobileTab.Files)
                                    }
                                },
                                onAddDevice = {
                                    accountOwner.submitDashboard(identity, dashboardUi, DashboardRequest.DeviceInvite) {
                                        val response = checkedProviderRequest(
                                            PROVIDER_APP_ID,
                                            JSONObject().apply {
                                                put("operation", "create_device_invite")
                                                put("expires_in_ms", 900_000)
                                            },
                                            expectedResult = "device_invite",
                                        )
                                        response.getJSONObject("data").getString("pairing_payload")
                                    }
                                },
                                onRenameDevice = { id ->
                                    if (refreshError == null && renameEditor == null &&
                                        accountOwner.requestResponsesReady(identity, dashboardUi, displayed)) {
                                        current.activeDeviceRenameTarget(identity.publicId, id)?.let {
                                            renameEditor = DeviceRenameEditor(it)
                                        }
                                    }
                                },
                                onRevokeDevice = { id ->
                                    current.deviceRevokeTarget(id)?.let { target ->
                                        if (!operationRunning && deviceRevokeController.open(target)) {
                                            accountOwner.clearDashboardFeedback()
                                            deviceRevokeConfirmation = deviceRevokeController.snapshot()
                                        }
                                    }
                                },
                                onRespondDevicePairing = { id, accept ->
                                    respond(displayed, IncomingRequestKind.DevicePairing, id, accept)
                                },
                            )
                            MobileTab.Files -> FileTransfersWorkspace(
                                accountName = { account ->
                                    if (account == identity.publicId) "Your account" else
                                        current.array("people").singleOrNull { it.optString("public_key") == account }
                                            ?.connectionDisplayName() ?: "Connected account"
                                },
                                deviceName = { recipient ->
                                    if (recipient.accountId == identity.publicId)
                                        current.array("devices").singleOrNull { it.optString("id") == recipient.deviceId }
                                            ?.optString("name").orEmpty()
                                    else "Connected device"
                                },
                                folderSync = filesContent,
                                onFolderSyncVisibilityChanged = onFolderSyncVisibilityChanged,
                                onOpenDevices = {
                                    requestedFilesPane = com.smallthingz.centeral.transfer.FilesPane.SendFiles
                                    onTab(MobileTab.Overview)
                                },
                                onOpenPeople = {
                                    requestedFilesPane = com.smallthingz.centeral.transfer.FilesPane.SendFiles
                                    onTab(MobileTab.People)
                                },
                                requestedPane = requestedFilesPane,
                                onPaneOpened = { requestedFilesPane = null },
                                incomingReview = requestedIncomingReview,
                                incomingReviewCurrent = { review ->
                                    activeTab == MobileTab.Files && devicesForeground && dashboardView.hasWindowFocus() &&
                                        requestedIncomingReview == review && draftAllowsIncomingReview() && accountOwner.requestResponsesReady(identity, dashboardUi, snapshot) &&
                                        transferRuntime.incomingReview(identity.publicId, accountGeneration) == review
                                },
                                onIncomingReviewFinished = { review ->
                                    if (requestedIncomingReview == review) requestedIncomingReview = null
                                },
                                requestedRecipient = requestedSendDevice,
                                isRecipientSelectionCurrent = { selection ->
                                    val transfer = com.smallthingz.centeral.transfer.FileTransferRuntime.get(application).snapshot()
                                    selection == requestedSendDevice && (selection == null ||
                                        (!transfer.retiring && !transfer.attaching &&
                                            accountOwner.requestResponsesReady(identity, dashboardUi, snapshot) &&
                                            snapshot?.value?.let { currentSnapshot ->
                                                com.smallthingz.centeral.transfer.ownDeviceSendSelection(currentSnapshot,
                                                    transfer.transfer?.owner, identity.publicId, accountGeneration,
                                                    selection.recipient.deviceId) == selection
                                            } == true))
                                },
                                onClearRecipientSelection = { requestedSendDevice = null },
                                appFolders = {
                                    val managedFolderState by application.managedFoldersUi.state.collectAsState()
                                    Column(Modifier.fillMaxSize()) {
                                        Column(Modifier.heightIn(max = 160.dp).verticalScroll(rememberScrollState())) {
                                            managedAppFilter?.let { appId ->
                                                Text(current.array("apps").singleOrNull { it.optString("id") == appId }
                                                    ?.optString("display_name")?.takeIf { it.isNotBlank() } ?: appId,
                                                    style = MaterialTheme.typography.titleMedium)
                                                TextButton(onClick = { managedAppFilter = null }) { Text("All app folders") }
                                            }
                                            managedOwnerError?.let { detail ->
                                                Text(detail, color = MaterialTheme.colorScheme.error)
                                            }
                                            if (managedFoldersOwner == null || managedOwnerError != null ||
                                                (managedFolderState.owner == managedFoldersOwner && managedFolderState.error != null)) {
                                                TextButton(onClick = { managedOwnerRefresh += 1 }, enabled = !operationRunning) {
                                                    Text("Refresh account status")
                                                }
                                            }
                                        }
                                        com.smallthingz.centeral.managedsync.ManagedFoldersWorkspace(
                                            owner = managedFoldersOwner, appId = managedAppFilter,
                                            appName = { appId -> current.array("apps").singleOrNull { it.optString("id") == appId }
                                                ?.optString("display_name")?.takeIf { it.isNotBlank() } ?: appId },
                                            modifier = Modifier.weight(1f),
                                        )
                                    }
                                },
                            )
                            MobileTab.Ssh, MobileTab.Desktops -> Unit // Restored routes normalize before rendering.
                            MobileTab.Tunnels -> NetworkWorkspace(
                                builtinTunnels, internetRouting, BuiltInTunnelBinding(identity.publicId, accountGeneration),
                                enabled = !operationRunning, modifier = Modifier.fillMaxSize(),
                                onOpenDevices = { onTab(MobileTab.Overview) },
                                onOpenPeople = { onTab(MobileTab.People) },
                            )
                            MobileTab.Apps -> {
                                LocalIntegrationAccessSection(
                                    snapshot = current, accountGeneration = accountGeneration,
                                    enabled = !operationRunning,
                                    onPermissionWork = { work ->
                                        accountOwner.submitDashboard(identity, dashboardUi, DashboardRequest.Mutation) {
                                            work()
                                            null
                                        }
                                    },
                                    readSavedAppFolderCount = { owner, appId ->
                                        application.managedSync.foldersForOwner(owner.accountId, accountGeneration,
                                            owner.providerGeneration, appId)?.folders?.size
                                    },
                                    onManageAppFolders = { appId ->
                                        managedAppFilter = appId
                                        requestedFilesPane = com.smallthingz.centeral.transfer.FilesPane.AppFolders
                                        onTab(MobileTab.Files)
                                    },
                                )
                                AppsPage(current, mutationsEnabled = !operationRunning,
                                    removalsEnabled = !operationRunning && removalReady, onManage = { feature ->
                                    when (feature) {
                                        BuiltInIntegration.FolderSync, BuiltInIntegration.FileSending -> {
                                            managedAppFilter = null
                                            requestedFilesPane = if (feature == BuiltInIntegration.FolderSync)
                                                com.smallthingz.centeral.transfer.FilesPane.FolderSync
                                            else com.smallthingz.centeral.transfer.FilesPane.SendFiles
                                            onTab(MobileTab.Files)
                                        }
                                        BuiltInIntegration.Tunnels, BuiltInIntegration.Internet -> {
                                            internetRouting.selectInternet(feature == BuiltInIntegration.Internet)
                                            onTab(MobileTab.Tunnels)
                                        }
                                    }
                                }) { appId ->
                                    current.appRemoveTarget(appId)?.let { target ->
                                        if (!operationRunning && removalReady && appRemoveConfirmation == null) {
                                            appRemovalReviewGate.begin()?.let { token ->
                                                val requestedRevision = accountOwner.snapshot().revision
                                                reviewedAppRemoval = null
                                                appRemovalReviewError = null
                                                appRemovalReviewLoad = token to target
                                                scope.launch {
                                                    try {
                                                        val reviewed = managedAppRemoval.review(
                                                            accountOwner, identity, accountGeneration, appId,
                                                        )
                                                        if (!appRemovalReviewGate.accepts(token)) return@launch
                                                        val owned = accountOwner.snapshot()
                                                        check(owned.identity == identity && owned.accountGeneration == accountGeneration &&
                                                            owned.revision == requestedRevision && owned.operation == null &&
                                                            owned.dashboard.operation == null) {
                                                            "The account changed while checking this integration. Close and review it again."
                                                        }
                                                        check(snapshot?.value?.appRemoveTarget(appId) != null) {
                                                            "This integration is no longer listed. Close and refresh the list."
                                                        }
                                                        if (!appRemovalReviewGate.complete(token)) return@launch
                                                        appRemovalReviewLoad = null
                                                        if (appRemoveController.open(AppRemoveTarget(reviewed.appId, reviewed.displayName))) {
                                                            reviewedAppRemoval = reviewed
                                                            accountOwner.clearDashboardFeedback()
                                                            appRemoveConfirmation = appRemoveController.snapshot()
                                                        } else {
                                                            responseAdmissionError = "The app review is no longer current. Open it again."
                                                        }
                                                    } catch (cancelled: CancellationException) {
                                                        throw cancelled
                                                    } catch (failure: Exception) {
                                                        if (appRemovalReviewGate.accepts(token)) {
                                                            appRemovalReviewError = failure.message ?: "This integration could not be checked."
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                SectionTitle("Services from integrations")
                                TunnelsPage(current, mutationsEnabled = !operationRunning) { appId, tunnelId ->
                                    mutate(appId, JSONObject().apply {
                                        put("operation", "remove_tunnel")
                                        put("tunnel_id", tunnelId)
                                    })
                                }
                            }
                            MobileTab.People -> PeoplePage(
                                current,
                                accountId = identity.publicId,
                                accountGeneration = accountGeneration,
                                revision = accountRevision,
                                mutationError = dashboardRequest.error,
                                onPermissionChange = ::applyPermission,
                                onCreateGroup = ::createPermissionGroup,
                                onRefresh = {
                                    scope.launch {
                                        nativeResult { refresh() }.onFailure { refreshError = it.message ?: "Provider unavailable" }
                                    }
                                },
                                mutationsEnabled = !operationRunning,
                                responsesEnabled = responsesEnabled,
                                connectionReviewOpen = connectionRemoveConfirmation != null,
                                onConnect = openConnect,
                                onRespond = { id, accept ->
                                    respond(displayed, IncomingRequestKind.Connection, id, accept)
                                },
                                onDisconnect = { publicKey ->
                                    current.connectionRemoveTarget(publicKey)?.let { target ->
                                        if (!operationRunning && connectionRemoveController.open(target)) {
                                            accountOwner.clearDashboardFeedback()
                                            connectionRemoveConfirmation = connectionRemoveController.snapshot()
                                        }
                                    }
                                },
                                onCancelRequest = { publicKey, requestId ->
                                    current.connectionRemoveTarget(publicKey, requestId)?.let { target ->
                                        if (!operationRunning && connectionRemoveController.open(target)) {
                                            accountOwner.clearDashboardFeedback()
                                            connectionRemoveConfirmation = connectionRemoveController.snapshot()
                                        }
                                    }
                                },
                                onDeleteGroup = { groupId ->
                                    current.groupDeleteTarget(groupId)?.let { group ->
                                        accountOwner.clearDashboardFeedback()
                                        groupDeleteController.open(group.id, group.name)
                                        groupDeleteConfirmation = groupDeleteController.snapshot()
                                    }
                                },
                            )
                            MobileTab.Account -> AccountPage(
                                identity = identity,
                                snapshot = current,
                                search = accountSearch,
                                onSearchChange = { accountSearch = it },
                                mutationsEnabled = !operationRunning,
                                responsesEnabled = responsesEnabled,
                                themeMode = themeMode,
                                onThemeMode = onThemeMode,
                                onPolicy = { policy ->
                                    mutate(request = JSONObject().apply {
                                        put("operation", "set_connection_policy")
                                        put("policy", policy)
                                    })
                                },
                                onRespond = { id, accept ->
                                    respond(displayed, IncomingRequestKind.Connection, id, accept)
                                },
                                canExport = !operationRunning,
                                onExport = { if (!operationRunning) secretOpen = true },
                                canLogout = !operationRunning && !accountOperationRunning,
                                onLogout = { !operationRunning && !accountOperationRunning && onLogout() },
                                onCopy = { value ->
                                    scope.launch {
                                        clipboard.setClipEntry(
                                            ClipEntry(ClipData.newPlainText("Centeral", value)),
                                        )
                                    }
                                },
                                debugConfirmLogout = debugConfirmLogout,
                            )
                        }
                        Spacer(Modifier.height(12.dp))
                    }
                }
            }
        }
    }
        }
    }
    if (connectOpen) key(identity.publicId, accountGeneration) {
        ConnectDialog(
            controls = accountOwner.snapshot().connectDialogControls(identity, accountGeneration),
            currentControls = {
                accountOwner.snapshot().connectDialogControls(identity, accountGeneration)
            },
            externalError = localError,
            onDraftEdit = { previous, proposed ->
                accountOwner.acceptConnectDraftEdit(
                    identity, dashboardUi, accountGeneration, dashboardRequest, previous, proposed,
                )
            },
            onDismiss = { connectOpen = false },
            onConnect = { publicKey ->
                mutate(request = JSONObject().apply {
                    put("operation", "connect")
                    put("public_key", publicKey)
                })
            },
        )
    }
    renameEditor?.takeIf { it.target.accountId == identity.publicId }?.let { editor ->
        DeviceRenameDialog(
            editor = editor,
            saveEnabled = !operationRunning && refreshError == null &&
                accountOwner.requestResponsesReady(identity, dashboardUi, snapshot),
            onEdit = { draft ->
                renameEditor?.takeIf { !it.submitting && !it.unknown }?.let {
                    renameEditor = it.copy(draft = draft, error = null)
                }
            },
            onDismiss = { if (renameEditor?.submitting == false) renameEditor = null },
            onSave = save@{
                val current = renameEditor ?: return@save
                if (current !== editor || current.submitting || current.unknown) return@save
                val owned = accountOwner.snapshot()
                if (owned.accountGeneration != accountGeneration || owned.sessionGeneration != sessionGeneration ||
                    refreshError != null || !accountOwner.requestResponsesReady(identity, dashboardUi, snapshot)) {
                    renameEditor = current.copy(error = "Devices are updating. Try again after they refresh.")
                    return@save
                }
                val receipt = CompletableDeferred<DeviceRenameOutcome>()
                val admitted = accountOwner.submitDashboard(identity, dashboardUi, DashboardRequest.Mutation) {
                    receipt.complete(renameLinkedDevice(
                        current.target,
                        current.draft,
                        readInventory = { JSONObject(RustBridge.nativeSnapshot()) },
                        requestForAccount = { request, account ->
                            RustBridge.nativeRequestForAccount(PROVIDER_APP_ID, request, account)
                        },
                    ))
                    null
                }
                if (admitted) {
                    val submitting = current.copy(submitting = true, error = null)
                    renameEditor = submitting
                    scope.launch {
                        val outcome = receipt.await()
                        if (renameEditor !== submitting) return@launch
                        renameEditor = when (outcome) {
                            DeviceRenameOutcome.Applied -> null
                            is DeviceRenameOutcome.Rejected -> current.copy(error = outcome.message)
                            DeviceRenameOutcome.Unknown -> current.copy(unknown = true, error = DEVICE_RENAME_UNKNOWN)
                        }
                    }
                } else {
                    renameEditor = current.copy(error = "The account is busy. Try again after Devices refresh.")
                }
            },
        )
    }
    connectionRemoveConfirmation?.let { confirmation ->
        val cancellingRequest = confirmation.target.outgoingRequestId != null
        val currentTarget = snapshot?.value?.connectionRemoveTarget(
            confirmation.target.publicKey, confirmation.target.outgoingRequestId,
        )
        val validationError = connectionRemoveController.validationError(confirmation, currentTarget)
        val cancelFocus = remember(connectionRemoveController) { FocusRequester() }
        val dismissConnectionRemove = {
            connectionRemoveController.dismiss(confirmation)
            connectionRemoveConfirmation = connectionRemoveController.snapshot()
        }
        AlertDialog(
            onDismissRequest = dismissConnectionRemove,
            title = { Text(if (cancellingRequest) "Cancel connection request?" else "Remove connection?") },
            text = {
                Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                    val name = currentTarget?.displayName ?: confirmation.target.displayName
                    if (name.isNotBlank() && name != confirmation.target.publicKey &&
                        name != softKey(confirmation.target.publicKey)) Text(name)
                    SelectionContainer { Text("Account ID\n" + confirmation.target.publicKey) }
                    Text(if (cancellingRequest)
                        "Cancelling removes this pending request. Reconnecting may require the other account to be online."
                    else "This removes the connection and closes its active sessions. Reconnecting may require the other account to be online.")
                    listOfNotNull(confirmation.error, validationError).distinct().forEach {
                        Text(
                            it,
                            color = MaterialTheme.colorScheme.error,
                            modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
                        )
                    }
                }
            },
            confirmButton = {
                Button(
                    enabled = !operationRunning && !confirmation.submitting && validationError == null,
                    colors = ButtonDefaults.buttonColors(
                        containerColor = MaterialTheme.colorScheme.error,
                        contentColor = MaterialTheme.colorScheme.onError,
                    ),
                    onClick = {
                        val owned = accountOwner.snapshot()
                        connectionRemoveController.confirm(
                            confirmation,
                            owned.identity?.publicId,
                            owned.accountGeneration,
                            dashboardUi,
                            snapshot?.value?.connectionRemoveTarget(
                                confirmation.target.publicKey, confirmation.target.outgoingRequestId,
                            ),
                            owned.operation == null && owned.dashboard.operation == null,
                        ) { publicKey ->
                            mutate(request = JSONObject().apply {
                                put("operation", "disconnect")
                                put("public_key", publicKey)
                            })
                        }
                        connectionRemoveConfirmation = connectionRemoveController.snapshot()
                    },
                ) { Text(when {
                    cancellingRequest && confirmation.submitting -> "Cancelling…"
                    cancellingRequest -> "Cancel request"
                    confirmation.submitting -> "Removing…"
                    else -> "Remove connection"
                }) }
            },
            dismissButton = {
                LaunchedEffect(connectionRemoveController, confirmation.target.publicKey) {
                    cancelFocus.requestFocus()
                }
                TextButton(
                    enabled = !confirmation.submitting,
                    modifier = Modifier.focusRequester(cancelFocus),
                    onClick = dismissConnectionRemove,
                ) { Text(if (cancellingRequest) "Keep request" else "Cancel") }
            },
        )
    }
    deviceRevokeConfirmation?.let { confirmation ->
        val currentTarget = snapshot?.value?.deviceRevokeTarget(confirmation.target.id)
        val validationError = deviceRevokeController.validationError(confirmation, currentTarget)
        val cancelFocus = remember(deviceRevokeController) { FocusRequester() }
        val dismissDeviceRevoke = {
            deviceRevokeController.dismiss(confirmation)
            deviceRevokeConfirmation = deviceRevokeController.snapshot()
        }
        AlertDialog(
            onDismissRequest = dismissDeviceRevoke,
            title = { Text("Remove device?") },
            text = {
                Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                    val name = currentTarget?.name ?: confirmation.target.name
                    if (name.isNotBlank()) Text(name)
                    SelectionContainer { Text("Device ID\n" + confirmation.target.id) }
                    Text("This device will lose access to the account and its active sessions will close. It must be paired again to regain access.")
                    listOfNotNull(confirmation.error, validationError).distinct().forEach {
                        Text(
                            it,
                            color = MaterialTheme.colorScheme.error,
                            modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
                        )
                    }
                }
            },
            confirmButton = {
                Button(
                    enabled = !operationRunning && !confirmation.submitting && validationError == null,
                    colors = ButtonDefaults.buttonColors(
                        containerColor = MaterialTheme.colorScheme.error,
                        contentColor = MaterialTheme.colorScheme.onError,
                    ),
                    onClick = {
                        val owned = accountOwner.snapshot()
                        deviceRevokeController.confirm(
                            confirmation,
                            owned.identity?.publicId,
                            owned.accountGeneration,
                            dashboardUi,
                            snapshot?.value?.deviceRevokeTarget(confirmation.target.id),
                            owned.operation == null && owned.dashboard.operation == null,
                        ) { id ->
                            mutate(request = JSONObject().apply {
                                put("operation", "revoke_device")
                                put("device_id", id)
                            })
                        }
                        deviceRevokeConfirmation = deviceRevokeController.snapshot()
                    },
                ) { Text(if (confirmation.submitting) "Removing…" else "Remove device") }
            },
            dismissButton = {
                LaunchedEffect(deviceRevokeController, confirmation.target.id) {
                    cancelFocus.requestFocus()
                }
                TextButton(
                    enabled = !confirmation.submitting,
                    modifier = Modifier.focusRequester(cancelFocus),
                    onClick = dismissDeviceRevoke,
                ) { Text("Cancel") }
            },
        )
    }
    appRemovalReviewLoad?.let { (token, target) ->
        val cancelReview = {
            if (appRemovalReviewGate.cancel(token)) {
                appRemovalReviewLoad = null
                appRemovalReviewError = null
            }
        }
        AlertDialog(
            onDismissRequest = cancelReview,
            title = { Text("Check integration") },
            text = {
                Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                    Text(target.displayName.ifBlank { target.id })
                    if (appRemovalReviewError == null) {
                        CircularProgressIndicator()
                        Text("Checking the current registration before you review removal. No data is being removed.")
                    } else {
                        Text(appRemovalReviewError.orEmpty(), color = MaterialTheme.colorScheme.error,
                            modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite })
                    }
                }
            },
            confirmButton = {},
            dismissButton = { TextButton(onClick = cancelReview) { Text(if (appRemovalReviewError == null) "Cancel" else "Close") } },
        )
    }
    appRemoveConfirmation?.let { confirmation ->
        val currentTarget = snapshot?.value?.appRemoveTarget(confirmation.target.id)
        val reviewed = reviewedAppRemoval
        val validationError = appRemoveController.validationError(confirmation, currentTarget)
            ?: builtInIntegration(confirmation.target.id)?.let { "Manage this built-in service from Files or Network." }
            ?: if (!confirmation.submitting && !dashboardRequest.cleanupPending &&
                (reviewed == null || reviewed.appId != confirmation.target.id ||
                    reviewed.accountId != identity.publicId || reviewed.accountGeneration != accountGeneration)) {
                "This review is no longer current. Close this dialog and review the integration again."
            } else null
        val cancelFocus = remember(appRemoveController) { FocusRequester() }
        val dismissAppRemove = {
            if (dashboardRequest.cleanupPending) appRemoveController.dismissOwnedFeedback(confirmation)
            else appRemoveController.dismiss(confirmation)
            appRemoveConfirmation = appRemoveController.snapshot()
            if (appRemoveConfirmation == null) reviewedAppRemoval = null
        }
        AlertDialog(
            onDismissRequest = dismissAppRemove,
            title = { Text("Remove saved integration data?") },
            text = {
                Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                    val name = confirmation.target.displayName
                    if (name.isNotBlank()) Text(name)
                    SelectionContainer { Text("App ID\n" + confirmation.target.id) }
                    Text("Centeral will first stop this app's managed folder jobs. Its saved folder configuration, registration, shared data stored by Centeral, access grants, and provider-owned tunnels will then be removed. Active sessions will close. Files in your chosen folders and Android folder permissions are kept. This does not revoke the app's Android permission to use Centeral. An app with the required local access can register again.")
                    listOfNotNull(confirmation.error, validationError).distinct().forEach {
                        Text(
                            it,
                            color = MaterialTheme.colorScheme.error,
                            modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
                        )
                    }
                }
            },
            confirmButton = {
                if (dashboardRequest.cleanupPending) {
                    Button(
                        enabled = dashboardRequest.canRetryCleanup,
                        onClick = { accountOwner.retryDashboardCleanup(identity, accountGeneration) },
                    ) { Text(if (dashboardRequest.cleanupRunning) "Finishing cleanup..." else "Retry cleanup") }
                } else {
                Button(
                    enabled = !operationRunning && !confirmation.submitting && validationError == null,
                    colors = ButtonDefaults.buttonColors(
                        containerColor = MaterialTheme.colorScheme.error,
                        contentColor = MaterialTheme.colorScheme.onError,
                    ),
                    onClick = {
                        val owned = accountOwner.snapshot()
                        appRemoveController.confirm(
                            confirmation,
                            owned.identity?.publicId,
                            owned.accountGeneration,
                            dashboardUi,
                            snapshot?.value?.appRemoveTarget(confirmation.target.id),
                            owned.operation == null && owned.dashboard.operation == null,
                        ) { id ->
                            val bound = reviewedAppRemoval
                            if (bound == null || bound.appId != id) false else {
                                managedAppRemoval.submit(accountOwner, identity, accountGeneration, dashboardUi, bound).also { admitted ->
                                    if (admitted) reviewedAppRemoval = null
                                }
                            }
                        }
                        appRemoveConfirmation = appRemoveController.snapshot()
                    },
                ) { Text(if (confirmation.submitting) "Removing…" else "Remove saved data") }
                }
            },
            dismissButton = {
                LaunchedEffect(appRemoveController, confirmation.target.id) {
                    cancelFocus.requestFocus()
                }
                TextButton(
                    enabled = !confirmation.submitting || dashboardRequest.cleanupPending,
                    modifier = Modifier.focusRequester(cancelFocus),
                    onClick = dismissAppRemove,
                ) { Text(if (dashboardRequest.cleanupPending) "Close dialog" else "Cancel") }
            },
        )
    }
    groupDeleteConfirmation?.let { confirmation ->
        val currentGroup = snapshot?.value?.groupDeleteTarget(confirmation.groupId)
        val localPublicKey = snapshot?.value?.optString("local_public_key").orEmpty()
        val validationError = groupDeleteController.validationError(confirmation, currentGroup, localPublicKey)
        val dismissGroupDelete = {
            groupDeleteController.dismiss(confirmation)
            groupDeleteConfirmation = groupDeleteController.snapshot()
        }
        AlertDialog(
            onDismissRequest = dismissGroupDelete,
            title = { Text("Delete group?") },
            text = {
                Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                    val name = currentGroup?.name ?: confirmation.groupName
                    if (name.isNotBlank()) Text(name)
                    Text("Group ID\n${confirmation.groupId}")
                    Text("Group membership and group-based access grants will be removed. Active group sessions will close.")
                    listOfNotNull(confirmation.error, validationError).distinct().forEach {
                        Text(
                            it,
                            color = MaterialTheme.colorScheme.error,
                            modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
                        )
                    }
                }
            },
            confirmButton = {
                Button(
                    enabled = !operationRunning && !confirmation.submitting && validationError == null,
                    onClick = {
                        val owned = accountOwner.snapshot()
                        val latest = snapshot?.value
                        groupDeleteController.confirm(
                            confirmation,
                            owned.identity?.publicId,
                            owned.accountGeneration,
                            dashboardUi,
                            latest?.groupDeleteTarget(confirmation.groupId),
                            latest?.optString("local_public_key").orEmpty(),
                            owned.operation == null && owned.dashboard.operation == null,
                        ) { groupId ->
                            mutate(request = JSONObject().apply {
                                put("operation", "delete_group")
                                put("group_id", groupId)
                            })
                        }
                        groupDeleteConfirmation = groupDeleteController.snapshot()
                    },
                ) { Text(if (confirmation.submitting) "Deleting…" else "Delete group") }
            },
            dismissButton = {
                TextButton(enabled = !confirmation.submitting, onClick = dismissGroupDelete) { Text("Cancel") }
            },
        )
    }
    if (secretOpen && !accountOperationRunning) SecretDialog(
        expectedIdentity = identity,
        accountOwner = accountOwner,
        onDismiss = { secretOpen = false },
    )
    invitePayload?.let { payload ->
        DeviceInviteDialog(
            payload = payload,
            isCurrent = { accountOwner.dashboardInvite(dashboardUi) == payload },
            onDismiss = { accountOwner.discardDashboardInvite(dashboardUi) },
        )
    }
}

private fun org.json.JSONArray.objects(): List<JSONObject> =
    (0 until length()).mapNotNull { optJSONObject(it) }

private fun JSONObject.array(name: String): List<JSONObject> =
    optJSONArray(name)?.objects().orEmpty()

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

private fun JSONObject.deviceRevokeTarget(deviceId: String): DeviceRevokeTarget? =
    array("devices").singleOrNull { it.optString("id") == deviceId }?.let {
        DeviceRevokeTarget(
            id = deviceId,
            name = it.optString("name"),
            revoked = it.optBoolean("revoked"),
            current = it.optBoolean("current"),
        )
    }

private fun JSONObject.appRemoveTarget(appId: String): AppRemoveTarget? =
    array("apps").singleOrNull { it.optString("id") == appId }?.let {
        AppRemoveTarget(appId, it.optString("display_name"))
    }

private fun JSONObject.groupDeleteTarget(groupId: String): GroupDeleteTarget? =
    array("groups").singleOrNull { it.optString("id") == groupId }?.let { group ->
        GroupDeleteTarget(
            id = groupId,
            name = group.optString("name"),
            members = group.array("members").map { member ->
                member.optString("public_key") to member.optString("role")
            },
        )
    }

private fun softKey(value: String): String = value.chunked(8).joinToString("\u200B")

@OptIn(ExperimentalMaterial3Api::class, ExperimentalLayoutApi::class)
@Composable
private fun ConnectDialog(
    controls: ConnectDialogControls,
    currentControls: () -> ConnectDialogControls,
    externalError: String?,
    onDraftEdit: (String, String) -> Boolean,
    onDismiss: () -> Unit,
    onConnect: (String) -> Unit,
) {
    var publicKey by rememberSaveable { mutableStateOf("") }
    var validationError by remember { mutableStateOf<String?>(null) }
    BasicAlertDialog(
        modifier = Modifier.safeDrawingPadding().imePadding(),
        properties = DialogProperties(decorFitsSystemWindows = false),
        onDismissRequest = { if (currentControls().draftEnabled) onDismiss() },
    ) {
        val focusManager = LocalFocusManager.current
        Surface(
            modifier = Modifier.fillMaxWidth(),
            shape = AlertDialogDefaults.shape,
            color = AlertDialogDefaults.containerColor,
            contentColor = AlertDialogDefaults.textContentColor,
            tonalElevation = AlertDialogDefaults.TonalElevation,
        ) {
            ProvideTextStyle(MaterialTheme.typography.bodyMedium) {
                // Scroll the complete dialog so the IME cannot collapse a weighted text slot.
                Column(
                    Modifier.verticalScroll(rememberScrollState()).padding(24.dp),
                    verticalArrangement = Arrangement.spacedBy(16.dp),
                ) {
                    Text("Connect to an account", style = MaterialTheme.typography.headlineSmall,
                        color = AlertDialogDefaults.titleContentColor)
                    OutlinedTextField(
                        value = publicKey,
                        onValueChange = {
                            if (onDraftEdit(publicKey, it)) {
                                publicKey = it.trim()
                                validationError = null
                            }
                        },
                        enabled = controls.draftEnabled,
                        label = { Text("Public connection ID") },
                        isError = validationError != null || externalError != null,
                        supportingText = { (validationError ?: externalError)?.let { Text(it) } },
                        modifier = Modifier.fillMaxWidth().onPreviewKeyEvent { event ->
                            if (event.type == KeyEventType.KeyDown && event.key == Key.Tab &&
                                !event.isCtrlPressed && !event.isAltPressed && !event.isMetaPressed
                            ) {
                                // Tab navigates this form instead of inserting trimmed whitespace.
                                focusManager.moveFocus(
                                    if (event.isShiftPressed) FocusDirection.Previous else FocusDirection.Next,
                                )
                                true
                            } else false
                        },
                    )
                    FlowRow(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.spacedBy(8.dp, Alignment.End),
                        verticalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        TextButton(enabled = controls.draftEnabled, onClick = {
                            if (currentControls().draftEnabled) onDismiss()
                        }) { Text("Cancel") }
                        Button(enabled = controls.submitEnabled, onClick = {
                            if (currentControls().submitEnabled) {
                                if (publicKey.length != 64 || publicKey.any { it !in "0123456789abcdefABCDEF" }) {
                                    validationError = "Enter the 64-character public connection ID"
                                } else {
                                    onConnect(publicKey.lowercase())
                                }
                            }
                        }) { Text(if (controls.sending) "Sending…" else "Send request") }
                    }
                }
            }
        }
    }
}

@Composable
private fun SectionTitle(value: String) {
    Text(
        value.uppercase(),
        style = MaterialTheme.typography.labelMedium,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
    )
}

@Composable
private fun Metric(label: String, value: Int, modifier: Modifier = Modifier) {
    Card(
        modifier = modifier,
        colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainer),
        elevation = CardDefaults.cardElevation(defaultElevation = 0.dp),
    ) {
        Column(Modifier.padding(14.dp)) {
            Text(value.toString(), style = MaterialTheme.typography.headlineSmall)
            Text(label, style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
    }
}

@OptIn(ExperimentalMaterial3Api::class, ExperimentalLayoutApi::class)
@Composable
private fun DeviceRenameDialog(
    editor: DeviceRenameEditor,
    saveEnabled: Boolean,
    onEdit: (String) -> Unit,
    onDismiss: () -> Unit,
    onSave: () -> Unit,
) {
    val name = normalizedDeviceName(editor.draft)
    val validationError = deviceNameError(name)
    val feedback = editor.error ?: validationError
    BasicAlertDialog(
        modifier = Modifier.safeDrawingPadding().imePadding(),
        properties = DialogProperties(decorFitsSystemWindows = false),
        onDismissRequest = onDismiss,
    ) {
        Surface(
            modifier = Modifier.fillMaxWidth(),
            shape = AlertDialogDefaults.shape,
            color = AlertDialogDefaults.containerColor,
            contentColor = AlertDialogDefaults.textContentColor,
            tonalElevation = AlertDialogDefaults.TonalElevation,
        ) {
            Column(
                Modifier.verticalScroll(rememberScrollState()).padding(24.dp),
                verticalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                Text("Rename device", style = MaterialTheme.typography.headlineSmall,
                    color = AlertDialogDefaults.titleContentColor)
                OutlinedTextField(
                    value = editor.draft,
                    onValueChange = onEdit,
                    readOnly = editor.submitting || editor.unknown,
                    label = { Text("Device name") },
                    singleLine = true,
                    keyboardOptions = KeyboardOptions(imeAction = ImeAction.Done),
                    isError = feedback != null,
                    modifier = Modifier.fillMaxWidth(),
                )
                feedback?.let {
                    Text(it, color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall,
                        modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite })
                }
                FlowRow(
                    Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(8.dp, Alignment.End),
                    verticalArrangement = Arrangement.spacedBy(4.dp),
                ) {
                    TextButton(enabled = !editor.submitting, onClick = onDismiss) {
                        Text(if (editor.unknown) "Close" else "Cancel")
                    }
                    Button(
                        enabled = saveEnabled && !editor.submitting && !editor.unknown &&
                            validationError == null && name != editor.target.name,
                        onClick = onSave,
                    ) { Text(if (editor.submitting) "Saving…" else "Save") }
                }
            }
        }
    }
}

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

@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun OverviewPage(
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
    meshState: DeviceMeshUiState = deviceMesh.state.collectAsState().value,
    nativeMesh: VpnStatus? = rememberDeviceMeshOutcome(meshState),
) {
    val devices = snapshot.array("devices").filter { !it.optBoolean("revoked") }
        .sortedByDescending { it.optBoolean("current") }
    val names = devices.groupingBy { deviceDisplayName(it.opt("name") as? String, it.optBoolean("current")) }.eachCount()
    val query = search.trim()
    val routes = installedOverviewRoutes(snapshot, meshBinding, inventoryCurrent, meshState, nativeMesh)
    // Search filters presentation; it does not change the mesh selection.
    val visibleDevices = devices.filter { overviewDeviceMatchesSearch(it, query, routes) }
    // This describes the accepted account inventory, retained during ordinary
    // background reads. It is not a peer connection or routing status.
    val singleCurrentDevice = inventoryCurrent && devices.singleOrNull()?.optBoolean("current") == true
    val showFirstDeviceGuidance = singleCurrentDevice && visibleDevices.any { it.optBoolean("current") }
    // Only the untouched recover-owner control moves. Any retained work stays above Search.
    val deferIdleRefresh = singleCurrentDevice &&
        snapshot.optString("local_public_key").equals(meshBinding.accountId, true) &&
        meshState == DeviceMeshUiState(binding = meshBinding) && nativeMesh == null
    val connectionStatus = remember(deviceMesh) {
        movableContentOf<DeviceMeshUiState, VpnStatus?> { state, native ->
            DeviceMeshStatusCard(deviceMesh, state, native)
        }
    }
    val searchFocus = remember { FocusRequester() }
    val searchContainer = remember { BringIntoViewRequester() }
    var searchFocused by remember { mutableStateOf(false) }
    suspend fun revealFocusedSearch() {
        // Check focus after layout so moving to another control wins over a pending reveal.
        withFrameNanos { }
        if (searchFocused) searchContainer.bringIntoView()
    }
    LaunchedEffect(searchFocused, search, showFirstDeviceGuidance) { revealFocusedSearch() }
    val availableMeshDevices = devices.filter { !it.optBoolean("current") }.map {
        MeshDeviceUi(it.optString("id"), deviceDisplayName(it.opt("name") as? String, false), devicePlatformLabel(it.optString("platform")))
    }
    LaunchedEffect(snapshot.optString("local_public_key"), meshState.binding, availableMeshDevices) {
        val binding = meshState.binding
        if (binding != null && snapshot.optString("local_public_key").equals(binding.accountId, true))
            deviceMesh.updateDevices(binding, availableMeshDevices)
    }
    FlowRow(
        modifier = Modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.SpaceBetween,
        verticalArrangement = Arrangement.spacedBy(4.dp),
    ) {
        Text("Your devices", style = MaterialTheme.typography.titleLarge,
            modifier = Modifier.align(Alignment.CenterVertically))
        Button(enabled = mutationsEnabled, onClick = onAddDevice) {
            Text("Add device")
        }
    }
    if (!deferIdleRefresh) connectionStatus(meshState, nativeMesh)
    liveStatus.sectionStatus?.let { status ->
        Text(status, style = MaterialTheme.typography.labelMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant)
    }
    Box(Modifier.fillMaxWidth().bringIntoViewRequester(searchContainer)) {
        TextField(
            value = search,
            onValueChange = onSearchChange,
            label = { Text("Search devices") },
            placeholder = { Text(if (routes.isEmpty()) "Name, platform or ID" else "Name, ID or address") },
            singleLine = true,
            trailingIcon = if (search.isEmpty()) null else {
                {
                    var clearFocused by remember { mutableStateOf(false) }
                    val showOutline = clearFocused && LocalInputModeManager.current.inputMode == InputMode.Keyboard
                    TextButton(
                        onClick = {
                            searchFocus.requestFocus()
                            onSearchChange("")
                        },
                        modifier = Modifier.onFocusChanged { clearFocused = it.isFocused }
                            .semantics { contentDescription = "Clear device search" },
                        border = if (showOutline) BorderStroke(2.dp, MaterialTheme.colorScheme.onSurface) else null,
                    ) {
                        Text("Clear")
                    }
                }
            },
            modifier = Modifier.fillMaxWidth().focusRequester(searchFocus)
                .onFocusChanged { searchFocused = it.isFocused },
        )
    }
    if (showFirstDeviceGuidance) {
        Text("Add another device to share files and app settings between your devices.",
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant)
    }
    if (query.isNotEmpty()) {
        val total = if (devices.size == 1) "1 device" else "${devices.size} devices"
        Text("${visibleDevices.size} of $total", style = MaterialTheme.typography.labelMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant)
        if (visibleDevices.isEmpty()) {
            // Losing the last address match can also shrink the status card above Search.
            LaunchedEffect(searchFocused) { revealFocusedSearch() }
            Text(if (routes.isEmpty()) "No matching devices. Try a different name, platform or device ID."
                else "No matching devices. Try a different name, device ID or address.",
                style = MaterialTheme.typography.bodyMedium)
        }
    }
    if (devices.isEmpty()) {
        InfoCard("No linked devices", "Add a device to this account to get started.", compact = true)
    }
    visibleDevices.forEach { device ->
        key(device.optString("id")) {
            val current = device.optBoolean("current")
            val name = deviceDisplayName(device.opt("name") as? String, current)
            val needsIdentityHint = names.getValue(name) > 1 || name == "Unnamed device"
            val liveConnection = liveStatus.connectionStatus(snapshot.optString("local_public_key"), device.optString("id"))
            val status = if (current) "This device" else liveConnection ?: "Linked"
            var detailsExpanded by remember(snapshot.optString("local_public_key"), device.optString("id")) {
                mutableStateOf(false)
            }
            val renameFocus = remember { FocusRequester() }
            var restoreRenameFocus by remember { mutableStateOf(false) }
            LaunchedEffect(renameDeviceId, inventoryCurrent) {
                if (renameDeviceId == device.optString("id")) restoreRenameFocus = true
                if (renameDeviceId == null && inventoryCurrent && restoreRenameFocus) {
                    // Wait until the modal window has returned focus to the activity.
                    withFrameNanos { }
                    if (detailsExpanded) renameFocus.requestFocus()
                    restoreRenameFocus = false
                }
            }
            val platform = devicePlatformLabel(device.optString("platform"))
            val fullSubtitle = listOf(platform, status,
                if (needsIdentityHint) "ID " + device.optString("id").take(12) + "…" else "",
            ).filter { it.isNotBlank() }.joinToString(" · ")
            val condensedStatus = !current && liveConnection != null && !detailsExpanded &&
                !needsIdentityHint && platform.isNotBlank()
            DeviceDetailsCard(
                title = name,
                subtitle = if (condensedStatus) status else fullSubtitle,
                subtitleDescription = fullSubtitle.takeIf { condensedStatus },
                expanded = detailsExpanded, onToggle = { detailsExpanded = !detailsExpanded },
                route = routes[device.optString("id")],
                showLiveMark = !current && liveConnection != null,
                sendFiles = if (current) null else ({
                    OutlinedButton(enabled = mutationsEnabled && responsesEnabled,
                        onClick = { onSendFiles(device.optString("id")) }) { Text("Send files") }
                }),
                selection = if (current) null else ({
                    DeviceMeshSelectionToggle(deviceMesh, device.optString("id"), name, mutationsEnabled && responsesEnabled)
                }),
            ) {
                OutlinedButton(enabled = mutationsEnabled && inventoryCurrent, modifier = Modifier.focusRequester(renameFocus),
                    onClick = { onRenameDevice(device.optString("id")) }) { Text("Rename device") }
                Text("Device ID", style = MaterialTheme.typography.labelSmall)
                SelectionContainer {
                    Text(device.optString("id"), fontFamily = FontFamily.Monospace,
                        style = MaterialTheme.typography.bodySmall)
                }
                if (!current) {
                    OutlinedButton(enabled = mutationsEnabled && responsesEnabled && meshState.canEditSelection,
                        onClick = { deviceMesh.openSubnet(device.optString("id")) }) { Text("Network access") }
                    TextButton(enabled = mutationsEnabled, onClick = { onRevokeDevice(device.optString("id")) },
                        colors = ButtonDefaults.textButtonColors(contentColor = MaterialTheme.colorScheme.error)) {
                        Text("Remove device")
                    }
                }
            }
        }
    }
    if (deferIdleRefresh) connectionStatus(meshState, nativeMesh)
    DeviceMeshSelectionActions(deviceMesh, mutationsEnabled && responsesEnabled,
        snapshot = snapshot, showEmptyHint = devices.isNotEmpty() && !showFirstDeviceGuidance)
    val requests = snapshot.array("device_pairing_requests")
    if (requests.isNotEmpty()) SectionTitle("Device requests")
    if (requests.isNotEmpty() && !responsesEnabled) {
        Text("Updating requests before another response.", color = MaterialTheme.colorScheme.onSurfaceVariant)
    }
    requests.forEach { request ->
        key(request.optString("id")) {
            InfoCard(
                deviceDisplayName(request.opt("device_name") as? String, false),
                devicePlatformLabel(request.optString("platform")) + " · Wants to join your account",
                deviceId = request.optString("id"),
                identityLabel = "Request ID", showIdentityInitially = true, compact = true,
            ) {
                Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    TextButton(modifier = Modifier.weight(1f), enabled = responsesEnabled,
                        onClick = { onRespondDevicePairing(request.optString("id"), false) }) { Text("Decline") }
                    Button(modifier = Modifier.weight(1f), enabled = responsesEnabled,
                        onClick = { onRespondDevicePairing(request.optString("id"), true) }) { Text("Approve") }
                }
            }
        }
    }
    val incoming = snapshot.array("connection_requests").count { it.optBoolean("incoming") }
    Column {
        Text("Other accounts receive only the access you share.",
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant)
        TextButton(onClick = { onNavigate(MobileTab.People) }) {
            Text(when (incoming) {
                0 -> "Manage people and access"
                1 -> "Review 1 account request"
                else -> "Review $incoming account requests"
            })
        }
    }
}

internal fun deviceDisplayName(name: String?, current: Boolean): String =
    name?.let(::normalizedDeviceName)?.takeIf { it.isNotEmpty() }
        ?: if (current) "This device" else "Unnamed device"

// Match desktop labels for known identifiers; preserve custom platform strings.
private fun devicePlatformLabel(platform: String): String = when (platform) {
    "linux" -> "Linux"
    "windows" -> "Windows"
    "macos" -> "macOS"
    "android" -> "Android"
    "ios" -> "iOS"
    "freebsd" -> "FreeBSD"
    else -> platform
}

@Composable
private fun DeviceDetailsCard(
    title: String,
    subtitle: String,
    subtitleDescription: String?,
    expanded: Boolean,
    onToggle: () -> Unit,
    showLiveMark: Boolean,
    route: InstalledOverviewRoute?,
    sendFiles: (@Composable () -> Unit)?,
    selection: (@Composable () -> Unit)?,
    details: @Composable () -> Unit,
) {
    Card(Modifier.fillMaxWidth(),
        colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow),
        elevation = CardDefaults.cardElevation(defaultElevation = 1.dp)) {
        Column(Modifier.fillMaxWidth().padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            val wideMetadata = LocalDensity.current.fontScale >= 1.5f
            val disclosure: @Composable () -> Unit = {
                var disclosureFocused by remember { mutableStateOf(false) }
                val focusBorder = if (disclosureFocused && LocalInputModeManager.current.inputMode == InputMode.Keyboard) {
                    Modifier.border(2.dp, MaterialTheme.colorScheme.onSurface, CircleShape)
                } else Modifier
                IconButton(onClick = onToggle, modifier = Modifier.size(48.dp)
                    .onFocusChanged { disclosureFocused = it.isFocused }
                    .then(focusBorder).semantics {
                        contentDescription = "Details for $title"
                        stateDescription = if (expanded) "Expanded" else "Collapsed"
                    }) {
                    Icon(if (expanded) Icons.Default.ExpandLess else Icons.Default.ExpandMore,
                        contentDescription = null, tint = MaterialTheme.colorScheme.primary)
                }
            }
            val markerColor = MaterialTheme.colorScheme.primary
            val firstTitleLine = MaterialTheme.typography.titleSmall.lineHeight
            val titleMarker = if (showLiveMark) Modifier.drawBehind {
                // Keep the marker in the existing leading gap beside the first name line.
                val centerOffset = 6.dp.toPx()
                val x = if (layoutDirection == LayoutDirection.Ltr) -centerOffset else size.width + centerOffset
                drawCircle(markerColor, 3.dp.toPx(), Offset(x, firstTitleLine.toPx() / 2))
            } else Modifier
            val metadata: @Composable () -> Unit = {
                val subtitleSemantics = if (subtitleDescription == null) Modifier else Modifier.semantics {
                    contentDescription = subtitleDescription
                }
                Text(subtitle, style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = subtitleSemantics)
                if (!expanded && route != null) {
                    Text(route.ipv4, style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
            }
            Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(8.dp),
                verticalAlignment = Alignment.Top) {
                selection?.invoke()
                Column(Modifier.weight(1f).align(Alignment.CenterVertically)) {
                    if (wideMetadata) {
                        // Reserve the disclosure's target in the title band only.
                        Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(8.dp),
                            verticalAlignment = Alignment.CenterVertically) {
                            Text(title, modifier = Modifier.weight(1f).then(titleMarker), style = MaterialTheme.typography.titleSmall)
                            disclosure()
                        }
                    } else {
                        Text(title, modifier = titleMarker, style = MaterialTheme.typography.titleSmall)
                    }
                    metadata()
                }
                if (!wideMetadata) disclosure()
            }
            if (expanded) {
                sendFiles?.invoke()
                route?.let { ExpandedDeviceAddresses(it) }
                HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                details()
            }
        }
    }
}

@Composable
private fun ExpandedDeviceAddresses(route: InstalledOverviewRoute) {
    Text("IP address", style = MaterialTheme.typography.labelSmall)
    SelectionContainer {
        Text(route.ipv4, style = MaterialTheme.typography.bodySmall, modifier = Modifier.fillMaxWidth())
    }
    route.hostname?.let { hostname ->
        var showHostname by remember(route) { mutableStateOf(false) }
        TextButton(onClick = { showHostname = !showHostname }, modifier = Modifier.semantics {
            stateDescription = if (showHostname) "Expanded" else "Collapsed"
        }) {
            Text(if (showHostname) "Hide hostname" else "Show hostname")
        }
        if (showHostname) {
            Text("Device hostname", style = MaterialTheme.typography.labelSmall)
            SelectionContainer {
                Text(hostname, style = MaterialTheme.typography.bodySmall, modifier = Modifier.fillMaxWidth())
            }
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun DetailsCard(
    title: String,
    subtitle: String,
    expanded: Boolean,
    onToggle: () -> Unit,
    details: @Composable () -> Unit,
) {
    Card(Modifier.fillMaxWidth(),
        colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow),
        elevation = CardDefaults.cardElevation(defaultElevation = 1.dp)) {
        Column(Modifier.fillMaxWidth().padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            FlowRow(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(8.dp),
                verticalArrangement = Arrangement.spacedBy(4.dp)) {
                Column(Modifier.weight(1f).widthIn(min = 180.dp).align(Alignment.CenterVertically)) {
                    Text(title, style = MaterialTheme.typography.titleSmall)
                    if (subtitle.isNotBlank()) {
                        Text(subtitle, style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant)
                    }
                }
                TextButton(onClick = onToggle, modifier = Modifier.heightIn(min = 48.dp).semantics {
                    contentDescription = "Details for $title"
                    stateDescription = if (expanded) "Expanded" else "Collapsed"
                }) { Text(if (expanded) "Hide details" else "Details") }
            }
            if (expanded) {
                HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                details()
            }
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun InfoCard(
    title: String,
    subtitle: String,
    deviceId: String? = null,
    identityLabel: String = "Device ID",
    showIdentityInitially: Boolean = false,
    compact: Boolean = false,
    details: (@Composable () -> Unit)? = null,
    action: (@Composable () -> Unit)? = null,
) {
    var identityExpanded by remember(deviceId) { mutableStateOf(showIdentityInitially) }
    Card(
        modifier = Modifier.fillMaxWidth(),
        colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow),
        elevation = CardDefaults.cardElevation(defaultElevation = 1.dp),
    ) {
        Column(
            Modifier.fillMaxWidth().padding(if (compact) 12.dp else 14.dp),
            verticalArrangement = Arrangement.spacedBy(if (compact) 4.dp else 12.dp),
        ) {
            Column(Modifier.fillMaxWidth()) {
                Text(title, style = MaterialTheme.typography.titleSmall)
                if (subtitle.isNotBlank()) {
                    Text(subtitle, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
                deviceId?.let { id ->
                    if (identityExpanded) {
                        Text(identityLabel, style = MaterialTheme.typography.labelSmall)
                        SelectionContainer {
                            Text(id, fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodySmall)
                        }
                    }
                }
            }
            if (deviceId != null || action != null) {
                FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    if (deviceId != null) {
                        TextButton(onClick = { identityExpanded = !identityExpanded }) {
                            Text(if (identityExpanded) "Hide identity" else "Identity details")
                        }
                    }
                    action?.invoke()
                }
            }
            details?.invoke()
        }
    }
}

@Composable
private fun AppsPage(
    snapshot: JSONObject,
    mutationsEnabled: Boolean,
    removalsEnabled: Boolean = mutationsEnabled,
    onManage: (BuiltInIntegration) -> Unit,
    onDelete: (String) -> Unit,
) {
    val resources = snapshot.array("resources")
    val registrations = snapshot.array("apps")
    Text("Saved integrations", style = MaterialTheme.typography.titleLarge)
    Text("Registered with this account. Sharing rules control access for other accounts.",
        style = MaterialTheme.typography.bodyMedium,
        color = MaterialTheme.colorScheme.onSurfaceVariant)
    if (registrations.isEmpty()) InfoCard("No registered integrations", "Connect a supported client to see its saved resources here.")
    registrations.forEach { app ->
        key(app.optString("id")) {
            val appId = app.optString("id")
            var detailsExpanded by remember(snapshot.optString("local_public_key"), appId) { mutableStateOf(false) }
            val builtin = builtInIntegration(appId)
            val appName = app.optString("display_name").takeUnless { it.isBlank() || it == "null" } ?: "Registered integration"
            val appResources = resources.filter { it.optJSONObject("key")?.optString("app_id") == appId }
            val resourceSummary = when (appResources.size) {
                0 -> "No resources"
                1 -> "1 resource"
                else -> "${appResources.size} resources"
            }
            DetailsCard(appName, if (builtin != null) "Built-in service · $resourceSummary" else resourceSummary,
                expanded = detailsExpanded, onToggle = { detailsExpanded = !detailsExpanded },
            ) {
                if (builtin != null) {
                    TextButton(enabled = mutationsEnabled, onClick = { onManage(builtin) }) {
                        Text(if (builtin == BuiltInIntegration.FolderSync || builtin == BuiltInIntegration.FileSending)
                            "Manage in Files" else "Manage in Network")
                    }
                }
                Text("Application ID", style = MaterialTheme.typography.labelSmall)
                SelectionContainer {
                    Text(appId, fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodySmall)
                }
                AppResourceDetails(appResources)
                if (builtin == null) {
                    TextButton(enabled = removalsEnabled, onClick = { onDelete(appId) },
                        colors = ButtonDefaults.textButtonColors(contentColor = MaterialTheme.colorScheme.error)) {
                        Text("Remove saved integration data…")
                    }
                }
            }
        }
    }
}

@Composable
private fun AppResourceDetails(resources: List<JSONObject>) {
    Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(8.dp)) {
        resources.forEach { resource ->
            HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
            Column(Modifier.fillMaxWidth().padding(start = 8.dp), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                val kind = when (resource.optString("kind")) {
                    "key_value" -> "Shared database"
                    "hyperdrive", "blob_store" -> "Shared files"
                    "append_only_log" -> "Shared log"
                    else -> "Shared data"
                }
                Text(resource.optString("display_name").takeUnless { it.isBlank() || it == "null" } ?: "Unnamed resource",
                    style = MaterialTheme.typography.bodyMedium)
                Text(kind, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                Text("Resource ID", style = MaterialTheme.typography.labelSmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                SelectionContainer {
                    Text(resource.optJSONObject("key")?.optString("resource_id").orEmpty(),
                        fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
            }
        }
    }
}

/** Navigation only; mutations remain owned by the existing account-bound review controllers. */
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

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun PeoplePage(
    snapshot: JSONObject,
    accountId: String,
    accountGeneration: Long,
    revision: Long,
    mutationError: String?,
    onPermissionChange: (GroupPermissionCommand) -> Boolean,
    onCreateGroup: (String) -> Boolean,
    onRefresh: () -> Unit,
    mutationsEnabled: Boolean,
    responsesEnabled: Boolean,
    connectionReviewOpen: Boolean,
    onConnect: () -> Unit,
    onRespond: (String, Boolean) -> Unit,
    onDisconnect: (String) -> Unit,
    onCancelRequest: (String, String) -> Unit,
    onDeleteGroup: (String) -> Unit,
) {
    val localPublicKey = snapshot.optString("local_public_key")
    var detailGroupId by remember(localPublicKey, accountGeneration) { mutableStateOf<String?>(null) }
    var accessGroupId by remember(accountId, accountGeneration) { mutableStateOf<String?>(null) }
    var createGroupOpen by remember(accountId, accountGeneration) { mutableStateOf(false) }
    val personNavigation = remember(accountId, accountGeneration) { PeopleDetailNavigation(accountId, accountGeneration) }
    var detailPersonKey by remember(personNavigation) { mutableStateOf<String?>(null) }
    LaunchedEffect(personNavigation, snapshot, revision) {
        detailPersonKey = personNavigation.reconcile(snapshot, accountGeneration)
    }
    val groups = snapshot.array("groups")
    Text("A connection alone does not grant access.",
        color = MaterialTheme.colorScheme.onSurfaceVariant)
    Button(enabled = mutationsEnabled, onClick = onConnect, modifier = Modifier.fillMaxWidth()) { Text("Connect another account") }
    val requests = snapshot.array("connection_requests").filter { it.optBoolean("incoming") }
    if (requests.isNotEmpty()) SectionTitle("Requests")
    if (requests.isNotEmpty() && !responsesEnabled) {
        Text("Updating requests before another response.", color = MaterialTheme.colorScheme.onSurfaceVariant)
    }
    requests.forEach { request ->
        key(request.optString("id")) {
            InfoCard("Connection request", request.connectionRequestMessage() ?: "Review this account before accepting.",
                deviceId = request.optString("public_key"), identityLabel = "Account ID", showIdentityInitially = true, compact = true) {
                Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    TextButton(modifier = Modifier.weight(1f), enabled = responsesEnabled, onClick = { onRespond(request.optString("id"), false) }) { Text("Decline") }
                    Button(modifier = Modifier.weight(1f), enabled = responsesEnabled, onClick = { onRespond(request.optString("id"), true) }) { Text("Accept") }
                }
            }
        }
    }
    val people = snapshot.array("people")
    val outgoingRequests = snapshot.array("connection_requests").filter { !it.optBoolean("incoming") }
    if (people.isEmpty() && outgoingRequests.isEmpty()) {
        Text(
            "No people yet. Connect to another account to get started.",
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
    val personLabels = connectionListLabels(people)
    people.forEachIndexed { index, person ->
        key(person.optString("public_key")) {
            val key = person.optString("public_key")
            val memberships = groups.count { group ->
                group.array("members").any { it.optString("public_key") == key }
            }
            Card(
                onClick = {
                    if (personNavigation.open(snapshot, accountGeneration, key)) detailPersonKey = key
                },
                enabled = key.isNotBlank() && people.count { it.optString("public_key") == key } == 1,
                modifier = Modifier.fillMaxWidth().semantics { contentDescription = "View ${personLabels[index]}" },
                colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow),
            ) {
                Row(Modifier.fillMaxWidth().padding(14.dp), verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(12.dp)) {
                    Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                        Text(personLabels[index], style = MaterialTheme.typography.titleSmall)
                        Text(person.connectionRelationshipLabel(),
                            style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                        Text(if (memberships == 1) "1 configured group" else "$memberships configured groups",
                            style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                    }
                    Text("Details", style = MaterialTheme.typography.labelLarge, color = MaterialTheme.colorScheme.primary)
                }
            }
        }
    }
    outgoingRequests.forEach { request ->
        val publicKey = request.optString("public_key")
        val requestId = request.optString("id")
        key(publicKey, requestId) {
            InfoCard("Waiting for approval", "Connection request pending",
                deviceId = publicKey, identityLabel = "Account ID", compact = true) {
                TextButton(
                    enabled = mutationsEnabled && snapshot.connectionRemoveTarget(publicKey, requestId) != null,
                    onClick = { onCancelRequest(publicKey, requestId) },
                ) { Text("Cancel request") }
            }
        }
    }
    FlowRow(
        modifier = Modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.SpaceBetween,
        verticalArrangement = Arrangement.spacedBy(4.dp),
    ) {
        Box(Modifier.align(Alignment.CenterVertically)) { SectionTitle("Groups") }
        TextButton(enabled = mutationsEnabled, onClick = { createGroupOpen = true }) { Text("Create group") }
    }
    if (groups.isEmpty()) Text("No groups yet.", color = MaterialTheme.colorScheme.onSurfaceVariant)
    groups.forEach { group ->
        key(group.optString("id")) {
            val count = group.optJSONArray("members")?.length() ?: 0
            val canDelete = groupDeleteAllowed(
                localPublicKey,
                group.array("members").map { member ->
                    member.optString("public_key") to member.optString("role")
                },
            )
            val memberLabel = if (count == 1) "member" else "members"
            val subtitle = "$count $memberLabel" + if (canDelete) "" else "\nOnly group admins can delete this group."
            InfoCard(group.optString("name"), subtitle, compact = true) {
                FlowRow(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalArrangement = Arrangement.spacedBy(4.dp),
                ) {
                    val groupId = group.optString("id")
                    TextButton(
                        enabled = groupId.isNotBlank() && groups.count { it.optString("id") == groupId } == 1,
                        onClick = { detailGroupId = groupId },
                        modifier = Modifier.semantics { contentDescription = "View details for ${group.optString("name")}" },
                    ) { Text("Details") }
                    if (snapshot.permissionGroup(groupId) != null) {
                        TextButton(onClick = { accessGroupId = groupId },
                            modifier = Modifier.semantics { contentDescription = "View access for ${group.optString("name")}" }) { Text("Access") }
                    }
                    TextButton(enabled = mutationsEnabled && canDelete, onClick = { onDeleteGroup(group.optString("id")) }) { Text("Delete") }
                }
            }
        }
    }
    detailPersonKey?.let { publicKey ->
        // Keep the identity selected while its existing access/removal review is open.
        if (accessGroupId == null && !connectionReviewOpen) {
            val index = people.indexOfFirst { it.optString("public_key") == publicKey }
            PersonDetailsDialog(
                person = people.singleOrNull { it.optString("public_key") == publicKey },
                title = personLabels.getOrNull(index) ?: "Person details",
                publicKey = publicKey, snapshot = snapshot,
                removeEnabled = mutationsEnabled && snapshot.connectionRemoveTarget(publicKey) != null,
                onAccess = { accessGroupId = it },
                onRemove = { onDisconnect(publicKey) },
                onDismiss = { personNavigation.dismiss(); detailPersonKey = null },
            )
        }
    }
    detailGroupId?.let { groupId ->
        GroupDetailsDialog(
            group = groups.singleOrNull { it.optString("id") == groupId },
            onDismiss = { detailGroupId = null },
        )
    }
    accessGroupId?.let { groupId ->
        GroupPermissionsDialog(
            snapshot = snapshot, groupId = groupId, accountId = accountId,
            accountGeneration = accountGeneration, revision = revision,
            operationRunning = !mutationsEnabled, mutationError = mutationError,
            onApply = onPermissionChange, onRefresh = onRefresh,
            onDismiss = { accessGroupId = null },
        )
    }
    if (createGroupOpen) {
        CreatePermissionGroupDialog(
            accountId = accountId, accountGeneration = accountGeneration,
            revision = revision, operationRunning = !mutationsEnabled, mutationError = mutationError,
            onCreate = onCreateGroup, onRefresh = onRefresh,
            onDismiss = { createGroupOpen = false },
        )
    }
}

@Composable
private fun PersonDetailsDialog(
    person: JSONObject?,
    title: String,
    publicKey: String,
    snapshot: JSONObject,
    removeEnabled: Boolean,
    onAccess: (String) -> Unit,
    onRemove: () -> Unit,
    onDismiss: () -> Unit,
) {
    var identityExpanded by remember(publicKey) { mutableStateOf(false) }
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text("Connection details") },
        text = {
            Column(Modifier.fillMaxWidth().heightIn(max = 420.dp).verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(12.dp)) {
                if (person == null) {
                    Text("This connection is no longer available in the current account view.")
                } else {
                    Text(title, style = MaterialTheme.typography.bodyLarge)
                    Text(person.connectionRelationshipLabel(),
                        color = MaterialTheme.colorScheme.onSurfaceVariant)
                    Text("Configured sharing", style = MaterialTheme.typography.titleSmall)
                    Text("Group memberships and saved rules. A connection alone does not grant access.",
                        style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                    val memberships = snapshot.array("groups").filter { group ->
                        group.array("members").any { it.optString("public_key") == publicKey }
                    }
                    if (memberships.isEmpty()) {
                        Text("No group memberships in this account view.", style = MaterialTheme.typography.bodySmall)
                    }
                    memberships.forEach { group ->
                        val groupId = group.optString("id")
                        Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                            Text(group.optString("name").ifBlank { "Unnamed group" }, style = MaterialTheme.typography.titleSmall)
                            val member = group.array("members").singleOrNull { it.optString("public_key") == publicKey }
                            val role = when (member?.optString("role")) {
                                "admin" -> "Admin"
                                "member" -> "Member"
                                "spectator" -> "Spectator"
                                else -> "Role unavailable"
                            }
                            val resourceCount = group.array("resources").size
                            Text("$role · $resourceCount configured resources",
                                style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                            if (snapshot.permissionGroup(groupId) != null) {
                                TextButton(onClick = { onAccess(groupId) }, modifier = Modifier.semantics {
                                    contentDescription = "Review configured access for ${group.optString("name")}"
                                }) { Text("Review group access") }
                            }
                        }
                    }
                    HorizontalDivider()
                    TextButton(onClick = { identityExpanded = !identityExpanded }, modifier = Modifier.semantics {
                        stateDescription = if (identityExpanded) "Expanded" else "Collapsed"
                    }) { Text(if (identityExpanded) "Hide identity" else "Identity details") }
                    if (identityExpanded) {
                        Text("Account ID", style = MaterialTheme.typography.labelLarge)
                        var identityFocused by remember(publicKey) { mutableStateOf(false) }
                        SelectionContainer(
                            modifier = Modifier.fillMaxWidth()
                                .onFocusChanged { identityFocused = it.hasFocus }
                                .border(2.dp, if (identityFocused) MaterialTheme.colorScheme.primary else Color.Transparent,
                                    RoundedCornerShape(8.dp))
                                .padding(6.dp),
                        ) {
                            Text(publicKey, modifier = Modifier.fillMaxWidth(), softWrap = true,
                                fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodySmall)
                        }
                    }
                    HorizontalDivider()
                    TextButton(enabled = removeEnabled, onClick = onRemove,
                        colors = ButtonDefaults.textButtonColors(contentColor = MaterialTheme.colorScheme.error)) {
                        Text("Remove connection…")
                    }
                }
            }
        },
        confirmButton = { TextButton(onClick = onDismiss) { Text("Close") } },
    )
}

@Composable
private fun GroupDetailsDialog(group: JSONObject?, onDismiss: () -> Unit) {
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text("Group details") },
        text = {
            Column(
                Modifier.fillMaxWidth().heightIn(max = 420.dp).verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                if (group == null) {
                    Text("This group is no longer available in the current account view.")
                } else {
                    Text(group.optString("name"), style = MaterialTheme.typography.titleSmall)
                    Text("Group ID", style = MaterialTheme.typography.labelLarge)
                    SelectionContainer {
                        Text(group.optString("id"), modifier = Modifier.fillMaxWidth(), softWrap = true, fontFamily = FontFamily.Monospace)
                    }
                    Text("Members", style = MaterialTheme.typography.titleSmall)
                    val members = group.array("members")
                    if (members.isEmpty()) Text("No members.")
                    members.forEach { member ->
                        Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                            SelectionContainer {
                                Text(member.optString("public_key"), modifier = Modifier.fillMaxWidth(), softWrap = true, fontFamily = FontFamily.Monospace)
                            }
                            Text(when (val role = member.optString("role")) {
                                "admin" -> "Admin"
                                "member" -> "Member"
                                "spectator" -> "Spectator"
                                else -> role.ifBlank { "Role unavailable" }
                            }, color = MaterialTheme.colorScheme.onSurfaceVariant)
                        }
                    }
                    Text("Shared resources", style = MaterialTheme.typography.titleSmall)
                    val resources = group.array("resources")
                    if (resources.isEmpty()) Text("No shared resources.")
                    resources.forEach { resource ->
                        SelectionContainer {
                            Text(
                                "App ID\n${resource.optString("app_id")}\nResource ID\n${resource.optString("resource_id")}",
                                modifier = Modifier.fillMaxWidth(),
                                softWrap = true,
                                fontFamily = FontFamily.Monospace,
                            )
                        }
                    }
                }
            }
        },
        confirmButton = { TextButton(onClick = onDismiss) { Text("Close") } },
    )
}

@Composable
private fun TunnelsPage(
    snapshot: JSONObject,
    mutationsEnabled: Boolean,
    onClose: (String, String) -> Unit,
) {
    val tunnels = snapshot.array("tunnels").filterNot {
        it.optString("owner_app") == BuildConfig.BUILTIN_TUNNELS_APP_ID
    }
    if (tunnels.isEmpty()) Text("Apps have not exposed any services.", color = MaterialTheme.colorScheme.onSurfaceVariant)
    tunnels.forEach { tunnel ->
        key(tunnel.optString("owner_app"), tunnel.optString("id")) {
            val allowed = tunnel.optJSONArray("allowed")?.objects().orEmpty().joinToString { target ->
                when (target.optString("type")) {
                    "device" -> "your device"
                    "account_device" -> "Account ${target.optString("public_key").take(12)} · Device ${target.optString("device_id").take(12)}"
                    "group" -> target.optString("group_id")
                    else -> target.optString("public_key").take(12)
                }
            }.ifBlank { "No external access" }
            InfoCard(
                tunnel.optString("display_name"),
                "${tunnel.optString("transport").uppercase()} · ${tunnel.optString("host")}:${tunnel.optInt("port")}\nAccess: $allowed",
            ) {
                TextButton(enabled = mutationsEnabled, onClick = {
                    onClose(tunnel.optString("owner_app"), tunnel.optString("id"))
                }) { Text("Close") }
            }
        }
    }
}

@Composable
private fun AccountPage(
    identity: Identity,
    snapshot: JSONObject,
    search: String,
    onSearchChange: (String) -> Unit,
    mutationsEnabled: Boolean,
    responsesEnabled: Boolean,
    themeMode: ThemeMode,
    onThemeMode: (ThemeMode) -> Unit,
    onPolicy: (String) -> Unit,
    onRespond: (String, Boolean) -> Unit,
    canExport: Boolean,
    onExport: () -> Unit,
    canLogout: Boolean,
    onLogout: () -> Boolean,
    onCopy: (String) -> Unit,
    debugConfirmLogout: Boolean = false,
) {
    var logoutConfirmationOpen by rememberSaveable { mutableStateOf(debugConfirmLogout) }
    SectionTitle("Public connection ID")
    Card(
        colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainer),
        elevation = CardDefaults.cardElevation(defaultElevation = 2.dp),
    ) {
        Row(Modifier.fillMaxWidth().padding(14.dp), verticalAlignment = Alignment.CenterVertically) {
            Text(softKey(identity.publicId), Modifier.weight(1f), fontFamily = FontFamily.Monospace)
            TextButton(onClick = { onCopy(identity.publicId) }) { Text("Copy") }
        }
    }
    SectionTitle("Appearance")
    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        ThemeMode.entries.forEach { mode ->
            androidx.compose.material3.FilterChip(
                selected = themeMode == mode,
                onClick = { onThemeMode(mode) },
                label = { Text(mode.name) },
            )
        }
    }
    SectionTitle("Connection mode")
    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        listOf("open" to "Manual", "mutual" to "Mutual").forEach { (value, label) ->
            androidx.compose.material3.FilterChip(
                selected = snapshot.optString("connection_policy") == value,
                enabled = mutationsEnabled,
                onClick = { onPolicy(value) },
                label = { Text(label) },
            )
        }
    }
    Text(
        "Manual: Approve incoming requests.\nMutual: Matching requests connect automatically; other requests need approval.\nLinked devices are unchanged. File and app access still follows your sharing permissions.",
        style = MaterialTheme.typography.bodySmall,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
    )
    SectionTitle("Connection requests")
    OutlinedTextField(
        value = search,
        onValueChange = onSearchChange,
        label = { Text("Search requests") },
        modifier = Modifier.fillMaxWidth(),
        singleLine = true,
    )
    val matching = snapshot.array("connection_requests").filter {
        it.optBoolean("incoming") && (search.isBlank() || it.optString("public_key").contains(search, true))
    }
    if (matching.isNotEmpty() && !responsesEnabled) {
        Text("Updating requests before another response.", color = MaterialTheme.colorScheme.onSurfaceVariant)
    }
    if (matching.isEmpty()) {
        Text(
            if (search.isBlank()) "No incoming requests" else "No matching requests",
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
    matching.forEach { request ->
        key(request.optString("id")) {
            InfoCard(softKey(request.optString("public_key")), request.connectionRequestMessage().orEmpty()) {
                Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    TextButton(modifier = Modifier.weight(1f), enabled = responsesEnabled, onClick = { onRespond(request.optString("id"), false) }) { Text("Decline") }
                    Button(modifier = Modifier.weight(1f), enabled = responsesEnabled, onClick = { onRespond(request.optString("id"), true) }) { Text("Accept") }
                }
            }
        }
    }
    OutlinedButton(onClick = onExport, enabled = canExport, modifier = Modifier.fillMaxWidth()) { Text("Export recovery key") }
    OutlinedButton(
        onClick = { if (canLogout) logoutConfirmationOpen = true },
        enabled = canLogout,
        modifier = Modifier.fillMaxWidth(),
    ) { Text("Log out") }
    if (logoutConfirmationOpen) {
        AlertDialog(
            onDismissRequest = { logoutConfirmationOpen = false },
            title = { Text("Log out of Centeral?") },
            text = {
                Text("This removes the account credential from this device. Synced data is kept.")
            },
            dismissButton = {
                TextButton(onClick = { logoutConfirmationOpen = false }) { Text("Cancel") }
            },
            confirmButton = {
                Button(
                    onClick = {
                        if (canLogout && onLogout()) logoutConfirmationOpen = false
                    },
                    enabled = canLogout,
                ) { Text("Log out") }
            },
        )
    }
}

private fun inviteExpiryLabel(expiresAt: Long, now: Long): String {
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

@Composable
private fun DeviceInviteDialog(payload: String, isCurrent: () -> Boolean, onDismiss: () -> Unit) {
    SensitiveScreenGuard()
    val context = LocalContext.current
    var copied by remember(payload) { mutableStateOf<Boolean?>(null) }
    val invite = remember(payload) { JSONObject(payload) }
    val code = remember(payload) { invite.getString("code") }
    val expiresAt = remember(payload) { invite.getLong("expires_at") }
    var now by remember(payload) { mutableLongStateOf(System.currentTimeMillis()) }
    LaunchedEffect(expiresAt) {
        while (now < expiresAt) {
            delay(1_000)
            now = System.currentTimeMillis()
        }
    }
    val expired = now >= expiresAt
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text("Add device") },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), horizontalAlignment = Alignment.CenterHorizontally) {
                if (!expired) {
                    CenteralQrCode(payload)
                    Spacer(Modifier.height(12.dp))
                    Text(code, fontFamily = FontFamily.Monospace)
                }
                Text(
                    inviteExpiryLabel(expiresAt, now),
                    color = if (expired) {
                        MaterialTheme.colorScheme.error
                    } else {
                        MaterialTheme.colorScheme.onSurfaceVariant
                    },
                )
                if (expired) {
                    Text(
                        "This invite has expired. Close it and create a new one before pairing.",
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                } else {
                    if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) {
                        Text(
                            "Copy is disabled on Android 8–9 because other apps can read the system clipboard. Enter the code on the other device.",
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    copied?.let { success ->
                        Text(
                            if (success) "Invitation copied" else "Could not copy invitation. Try again.",
                            color = if (success) MaterialTheme.colorScheme.onSurfaceVariant else MaterialTheme.colorScheme.error,
                            modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
                        )
                    }
                }
            }
        },
        confirmButton = { Button(onClick = onDismiss) { Text("Done") } },
        dismissButton = {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                TextButton(
                    enabled = !expired,
                    onClick = {
                        now = System.currentTimeMillis()
                        copied = if (now < expiresAt) copyDeviceInvite(context, payload, expiresAt, isCurrent) else null
                    },
                ) { Text("Copy invitation") }
            }
        },
    )
}

@Composable
private fun CenteralQrCode(payload: String) {
    val matrix = remember(payload) { QRCodeWriter().encode(payload, BarcodeFormat.QR_CODE, 256, 256) }
    Canvas(Modifier.size(220.dp)) {
        drawRect(Color.White)
        val cellWidth = size.width / matrix.width
        val cellHeight = size.height / matrix.height
        for (x in 0 until matrix.width) {
            for (y in 0 until matrix.height) {
                if (matrix[x, y]) {
                    drawRect(
                        color = Color.Black,
                        topLeft = androidx.compose.ui.geometry.Offset(x * cellWidth, y * cellHeight),
                        size = androidx.compose.ui.geometry.Size(cellWidth, cellHeight),
                    )
                }
            }
        }
    }
}

@Composable
private fun SecretDialog(
    expectedIdentity: Identity,
    accountOwner: AccountOperationOwner<Identity>,
    onDismiss: () -> Unit,
) {
    SensitiveScreenGuard()
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    var secret by remember { mutableStateOf<String?>(null) }
    var revealError by remember { mutableStateOf<String?>(null) }
    var revealing by remember { mutableStateOf(false) }
    var requestGeneration by remember { mutableLongStateOf(0L) }
    val dismiss = {
        requestGeneration++
        secret = null
        revealError = null
        onDismiss()
    }
    DisposableEffect(accountOwner, expectedIdentity) {
        onDispose {
            requestGeneration++
            secret = null
            revealError = null
        }
    }
    fun reveal() {
        if (revealing) return
        val generation = ++requestGeneration
        revealing = true
        revealError = null
        scope.launch {
            try {
                val result = accountOwner.readIfCurrent(expectedIdentity) {
                    RustBridge.nativeExportSecret()
                }
                if (generation != requestGeneration) return@launch
                if (result == null) {
                    revealError = "Account state changed. Close this dialog and try again."
                } else {
                    result.onSuccess { secret = it }
                        .onFailure { revealError = it.message ?: "Could not reveal recovery key" }
                }
            } finally {
                if (generation == requestGeneration) revealing = false
            }
        }
    }
    AlertDialog(
        onDismissRequest = dismiss,
        title = { Text("Recovery key") },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState())) {
                Text("Anyone with this key controls your account.")
                Spacer(Modifier.height(12.dp))
                if (secret == null) {
                    OutlinedButton(onClick = ::reveal, enabled = !revealing) {
                        Text(if (revealing) "Revealing…" else "Reveal key")
                    }
                } else {
                    Text(secret.orEmpty(), fontFamily = FontFamily.Monospace)
                    if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) {
                        Spacer(Modifier.height(12.dp))
                        Text(
                            "Copy is disabled on Android 8–9 because other apps can read the system clipboard.",
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                }
                revealError?.let {
                    Text(
                        it,
                        color = MaterialTheme.colorScheme.error,
                        modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
                    )
                }
            }
        },
        confirmButton = {
            if (secret != null && Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                Button(onClick = {
                    if (ProcessRecoveryClipboard.copy(context, secret.orEmpty())) {
                        dismiss()
                    } else {
                        revealError = "Could not copy recovery key. Try again."
                    }
                }) { Text("Copy") }
            }
        },
        dismissButton = { TextButton(onClick = dismiss) { Text("Close") } },
    )
}

@Composable
private fun InlineError(message: String?, onDismiss: () -> Unit) {
    AnimatedVisibility(
        visible = message != null,
        enter = fadeIn() + slideInVertically { it / 2 },
        exit = fadeOut(),
    ) {
        message?.let {
            Column(Modifier.fillMaxWidth().padding(top = 12.dp)) {
                Text(it, color = MaterialTheme.colorScheme.error)
                TextButton(onClick = onDismiss) { Text("Dismiss") }
            }
        }
    }
}
