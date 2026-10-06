package com.smallthingz.centeral

import android.Manifest
import android.app.Activity
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.ContextWrapper
import android.content.Intent
import android.content.pm.ApplicationInfo
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.PersistableBundle
import android.view.WindowManager
import androidx.activity.ComponentActivity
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
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.NavigationBarItem
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.dynamicDarkColorScheme
import androidx.compose.material3.dynamicLightColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.graphics.Color
import androidx.compose.foundation.Canvas
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.ClipEntry
import androidx.compose.ui.platform.LocalClipboard
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalInspectionMode
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.google.zxing.BarcodeFormat
import com.google.zxing.qrcode.QRCodeWriter
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import org.json.JSONObject
import java.security.MessageDigest

private const val PROVIDER_APP_ID = "com.smallthingz.centeral.android"
private const val CLIPBOARD_IS_SENSITIVE = "android.content.extra.IS_SENSITIVE"
private const val RECOVERY_CLIPBOARD_CLEAR_DELAY_MS = 60_000L

private fun recoveryClipboardDigest(value: CharSequence): ByteArray =
    MessageDigest.getInstance("SHA-256").digest(value.toString().toByteArray(Charsets.UTF_8))

private fun clipboardStillContainsRecoveryKey(
    current: ClipData?,
    expectedDigest: ByteArray,
): Boolean {
    if (current?.itemCount != 1) return false
    val text = current.getItemAt(0).text ?: return false
    return MessageDigest.isEqual(recoveryClipboardDigest(text), expectedDigest)
}

private data class Identity(val authenticated: Boolean, val publicId: String = "")
private enum class ThemeMode { System, Light, Dark }

private object ProcessAccountOperations {
    private var filesPath: String? = null
    private var owner: AccountOperationOwner<Identity>? = null

    @Synchronized
    fun get(filesDir: String): AccountOperationOwner<Identity> {
        owner?.let {
            check(filesPath == filesDir) { "Account storage changed during this process" }
            return it
        }
        val handler = Handler(Looper.getMainLooper())
        return AccountOperationOwner(
            bootstrap = { parseIdentity(RustBridge.nativeBootstrap(filesDir)) },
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
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        RustBridge.initialize(this)
        CenteralBackgroundService.start(this)
        if (Build.VERSION.SDK_INT >= 33 && ContextCompat.checkSelfPermission(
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
        setContent {
            var themeMode by rememberSaveable { mutableStateOf(ThemeMode.System) }
            CenteralTheme(themeMode) {
                CenteralApp(
                    filesDir = filesDir.absolutePath,
                    themeMode = themeMode,
                    onThemeMode = { themeMode = it },
                    debugInitialTab = if (debuggable) {
                        intent.getStringExtra("debug_tab")
                    } else {
                        null
                    },
                    debugConfirmLogout = debuggable &&
                        intent.getBooleanExtra("debug_confirm_logout", false),
                )
            }
        }
    }
}

@Composable
private fun CenteralTheme(mode: ThemeMode, content: @Composable () -> Unit) {
    val context = LocalContext.current
    val systemDark = androidx.compose.foundation.isSystemInDarkTheme()
    val dark = when (mode) {
        ThemeMode.System -> systemDark
        ThemeMode.Light -> false
        ThemeMode.Dark -> true
    }
    val colors = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S && !LocalInspectionMode.current) {
        if (dark) dynamicDarkColorScheme(context) else dynamicLightColorScheme(context)
    } else if (dark) darkColorScheme() else lightColorScheme()
    MaterialTheme(colorScheme = colors) {
        Surface(
            modifier = Modifier.fillMaxSize(),
            color = MaterialTheme.colorScheme.background,
            content = content,
        )
    }
}

@Composable
private fun CenteralApp(
    filesDir: String,
    themeMode: ThemeMode,
    onThemeMode: (ThemeMode) -> Unit,
    debugInitialTab: String? = null,
    debugConfirmLogout: Boolean = false,
) {
    val accountOwner = remember(filesDir) { ProcessAccountOperations.get(filesDir) }
    var accountState by remember(accountOwner) { mutableStateOf(accountOwner.snapshot()) }
    // Only navigation is saved. Pairing capabilities stay in transient dialog memory.
    var joinOpen by rememberSaveable { mutableStateOf(false) }
    LaunchedEffect(accountState.identity?.authenticated) {
        if (accountState.identity?.authenticated == true) joinOpen = false
    }
    val lifecycle = (LocalContext.current.findActivity() as? ComponentActivity)?.lifecycle
    DisposableEffect(accountOwner, lifecycle) {
        val subscription = accountOwner.subscribe { accountState = it }
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_START) accountOwner.reconcile()
        }
        lifecycle?.addObserver(observer)
        onDispose {
            lifecycle?.removeObserver(observer)
            subscription.close()
        }
    }

    fun runNative(kind: AccountOperation, operation: () -> String) {
        accountOwner.submit(kind) { parseIdentity(operation()) }
    }

    AnimatedContent(targetState = accountState.identity, label = "account") { current ->
        when {
            current == null -> Box(Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
                CircularProgressIndicator()
            }
            current.authenticated -> DashboardScreen(
                identity = current,
                error = accountState.error,
                onClearError = accountOwner::clearError,
                onLogout = { runNative(AccountOperation.Logout, RustBridge::nativeLogout) },
                themeMode = themeMode,
                onThemeMode = onThemeMode,
                debugInitialTab = debugInitialTab,
                debugConfirmLogout = debugConfirmLogout,
            )
            else -> OnboardingScreen(
                error = accountState.error,
                operation = accountState.operation,
                onClearError = accountOwner::clearError,
                onCreate = { runNative(AccountOperation.Create, RustBridge::nativeCreateAccount) },
                onRestore = { secret -> runNative(AccountOperation.Restore) { RustBridge.nativeRestoreAccount(secret) } },
                onOpenJoin = { joinOpen = true },
            )
        }
    }
    // Register the scanner regardless of onboarding, bootstrap or dialog visibility.
    // Its ActivityResult key/consumer must exist when a recreated Activity receives it.
    DeviceScanDialog(
        open = joinOpen,
        allowJoin = accountState.identity?.authenticated != true,
        onDismiss = { joinOpen = false },
        onJoin = { invite ->
            runNative(AccountOperation.Join) {
                RustBridge.nativeJoinDeviceInvite(invite, Build.MODEL.orEmpty(), "Android")
            }
        },
        externalError = accountState.error,
        waitingForApproval = accountState.operation == AccountOperation.Join,
        operationRunning = accountState.operation != null,
    )
}

@Composable
private fun OnboardingScreen(
    error: String?,
    operation: AccountOperation?,
    onClearError: () -> Unit,
    onCreate: () -> Unit,
    onRestore: (String) -> Unit,
    onOpenJoin: () -> Unit,
) {
    val operationRunning = operation != null
    var restoreOpen by remember { mutableStateOf(false) }
    Box(Modifier.fillMaxSize().padding(24.dp), contentAlignment = Alignment.Center) {
        Column(Modifier.fillMaxWidth().verticalScroll(rememberScrollState()), horizontalAlignment = Alignment.CenterHorizontally) {
            Text("C", style = MaterialTheme.typography.displaySmall, color = MaterialTheme.colorScheme.primary)
            Spacer(Modifier.height(18.dp))
            Text("Centeral", style = MaterialTheme.typography.headlineMedium)
            Text("One account. Every device.", color = MaterialTheme.colorScheme.onSurfaceVariant)
            Spacer(Modifier.height(36.dp))
            if (operationRunning) {
                Text(
                    when (operation) {
                        AccountOperation.Join -> "Waiting for approval on an existing device"
                        AccountOperation.Restore -> "Restoring account…"
                        AccountOperation.Bootstrap -> "Checking account…"
                        else -> "Applying account change…"
                    },
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                Spacer(Modifier.height(12.dp))
            }
            Button(
                onClick = onCreate,
                modifier = Modifier.fillMaxWidth(),
                enabled = !operationRunning,
            ) { Text(if (operationRunning) "Working…" else "Create account") }
            Spacer(Modifier.height(10.dp))
            OutlinedButton(onClick = { onClearError(); onOpenJoin() }, enabled = !operationRunning, modifier = Modifier.fillMaxWidth()) {
                Text("Connect to a device")
            }
            TextButton(onClick = { onClearError(); restoreOpen = true }, enabled = !operationRunning) { Text("Restore with recovery key") }
            InlineError(error, onClearError)
        }
    }
    if (restoreOpen) RecoveryDialog(
        onDismiss = { restoreOpen = false },
        onRestore = onRestore,
        externalError = error,
        operationRunning = operationRunning,
    )
}

@Composable
private fun RecoveryDialog(
    onDismiss: () -> Unit,
    onRestore: (String) -> Unit,
    externalError: String? = null,
    operationRunning: Boolean = false,
) {
    SensitiveScreenGuard()
    var secret by remember { mutableStateOf("") }
    var localError by remember { mutableStateOf<String?>(null) }
    AlertDialog(
        onDismissRequest = { if (!operationRunning) onDismiss() },
        icon = { Text("◆") },
        title = { Text("Restore account") },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState())) {
                OutlinedTextField(
                    value = secret,
                    enabled = !operationRunning,
                    onValueChange = { secret = it.trim(); localError = null },
                    label = { Text("Recovery key") },
                    isError = localError != null || externalError != null,
                    supportingText = { (localError ?: externalError)?.let { Text(it) } },
                    visualTransformation = PasswordVisualTransformation(),
                    keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Password),
                    minLines = 2,
                )
            }
        },
        confirmButton = {
            Button(enabled = !operationRunning, onClick = {
                if (secret.length != 64 || secret.any { it !in "0123456789abcdefABCDEF" }) localError = "Enter the 64-character hexadecimal key"
                else onRestore(secret)
            }) { Text(if (operationRunning) "Restoring…" else "Restore") }
        },
        dismissButton = { TextButton(onClick = onDismiss, enabled = !operationRunning) { Text("Cancel") } },
    )
}

@Composable
private fun DeviceScanDialog(
    open: Boolean,
    allowJoin: Boolean,
    onDismiss: () -> Unit,
    onJoin: (String) -> Unit,
    externalError: String? = null,
    waitingForApproval: Boolean = false,
    operationRunning: Boolean = waitingForApproval,
) {
    var invite by remember { mutableStateOf("") }
    var scanned by remember { mutableStateOf(false) }
    var error by remember { mutableStateOf<String?>(null) }
    val context = LocalContext.current
    val scanner = rememberLauncherForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
        if (!open || !allowJoin) return@rememberLauncherForActivityResult
        val contents = result.data?.getStringExtra(QrScannerActivity.EXTRA_RESULT)
        if (contents.isNullOrBlank()) {
            result.data?.getStringExtra(QrScannerActivity.EXTRA_ERROR)?.let { error = it }
        } else {
            invite = contents
            scanned = true
            error = null
        }
    }
    LaunchedEffect(open, allowJoin) {
        if (!open || !allowJoin) {
            invite = ""
            scanned = false
            error = null
        }
    }
    if (!open || !allowJoin) return
    SensitiveScreenGuard()
    AlertDialog(
        onDismissRequest = { if (!operationRunning) onDismiss() },
        icon = { Text("▦") },
        title = { Text("Connect device") },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState())) {
                Button(
                    enabled = !operationRunning,
                    onClick = {
                        scanner.launch(Intent(context, QrScannerActivity::class.java))
                    },
                    modifier = Modifier.fillMaxWidth(),
                ) { Text(if (scanned) "QR code scanned" else "Scan QR code") }
                Spacer(Modifier.height(12.dp))
                OutlinedTextField(
                    value = if (scanned) "Pairing details ready" else invite,
                    enabled = !operationRunning,
                    onValueChange = { invite = it; scanned = false; error = null },
                    label = { Text("Pairing code") },
                    placeholder = { Text("CNT-XXXX-XXXX-XXXX-XXXX-XXXX") },
                    isError = error != null || externalError != null,
                    supportingText = { (error ?: externalError)?.let { Text(it) } },
                    singleLine = !scanned,
                )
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
                if (invite.isBlank()) error = "Scan or enter an invite" else onJoin(invite)
            }) { Text(if (waitingForApproval) "Waiting…" else if (operationRunning) "Checking…" else "Request access") }
        },
        dismissButton = { TextButton(onClick = onDismiss, enabled = !operationRunning) { Text("Cancel") } },
    )
}

private enum class MobileTab { Overview, Apps, People, Tunnels, Account }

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

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun DashboardScreen(
    identity: Identity,
    error: String?,
    onClearError: () -> Unit,
    onLogout: () -> Unit,
    themeMode: ThemeMode,
    onThemeMode: (ThemeMode) -> Unit,
    debugInitialTab: String? = null,
    debugConfirmLogout: Boolean = false,
) {
    val clipboard = LocalClipboard.current
    var tab by rememberSaveable {
        mutableStateOf(
            MobileTab.entries.firstOrNull { it.name.equals(debugInitialTab, ignoreCase = true) }
                ?: MobileTab.Overview,
        )
    }
    var snapshot by remember { mutableStateOf<JSONObject?>(null) }
    var secretOpen by remember { mutableStateOf(false) }
    var invitePayload by remember { mutableStateOf<String?>(null) }
    var localError by remember { mutableStateOf<String?>(null) }
    var refreshError by remember { mutableStateOf<String?>(null) }
    var operationRunning by remember { mutableStateOf(false) }
    var connectOpen by remember { mutableStateOf(false) }
    var connectionStatus by remember { mutableStateOf<String?>(null) }
    val providerLock = remember { Mutex() }
    val scope = rememberCoroutineScope()
    val lifecycle = (LocalContext.current.findActivity() as? ComponentActivity)?.lifecycle
    var foreground by remember(lifecycle) {
        mutableStateOf(lifecycle?.currentState?.isAtLeast(Lifecycle.State.STARTED) != false)
    }
    DisposableEffect(lifecycle) {
        val observer = LifecycleEventObserver { owner, _ ->
            foreground = owner.lifecycle.currentState.isAtLeast(Lifecycle.State.STARTED)
        }
        lifecycle?.addObserver(observer)
        onDispose { lifecycle?.removeObserver(observer) }
    }

    suspend fun refresh() {
        providerLock.withLock {
            snapshot = withContext(Dispatchers.IO) { JSONObject(RustBridge.nativeSnapshot()) }
            refreshError = null
        }
    }

    fun mutate(appId: String = PROVIDER_APP_ID, request: JSONObject) {
        if (operationRunning) return
        operationRunning = true
        localError = null
        scope.launch {
            try {
                nativeResult {
                    providerLock.withLock {
                        withContext(Dispatchers.IO) { checkedProviderRequest(appId, request) }
                    }
                }.onSuccess {
                    if (request.optString("operation") == "connect") {
                        connectOpen = false
                        connectionStatus = "Connection request sent"
                    }
                }.onFailure { localError = it.message ?: "Request failed" }
            } finally {
                operationRunning = false
            }
        }
    }

    LaunchedEffect(identity.publicId, foreground) {
        if (!foreground) return@LaunchedEffect
        while (true) {
            nativeResult { refresh() }.onFailure { refreshError = it.message ?: "Provider unavailable" }
            kotlinx.coroutines.delay(1_000)
        }
    }

    Scaffold(
        topBar = {
            TopAppBar(
                title = { Text(if (tab == MobileTab.Overview) "Centeral" else tab.name) },
            )
        },
        bottomBar = {
            androidx.compose.material3.NavigationBar {
                MobileTab.entries.forEach { item ->
                    NavigationBarItem(
                        selected = tab == item,
                        onClick = { tab = item },
                        icon = {
                            Text(
                                when (item) {
                                    MobileTab.Overview -> "◫"
                                    MobileTab.Apps -> "◆"
                                    MobileTab.People -> "◎"
                                    MobileTab.Tunnels -> "⇄"
                                    MobileTab.Account -> "●"
                                },
                            )
                        },
                        label = { Text(item.name) },
                    )
                }
            }
        },
    ) { padding ->
        val bodyModifier = Modifier
            .padding(padding)
            .padding(horizontal = 16.dp)
            .fillMaxSize()
            .verticalScroll(rememberScrollState())
        val current = snapshot
        if (current == null) {
            Box(bodyModifier, contentAlignment = Alignment.Center) {
                Column(horizontalAlignment = Alignment.CenterHorizontally) {
                    if (refreshError == null) CircularProgressIndicator()
                    else Text(refreshError.orEmpty(), color = MaterialTheme.colorScheme.error)
                    Text("Loading provider data…", color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
            }
        } else {
            Column(bodyModifier, verticalArrangement = Arrangement.spacedBy(12.dp)) {
                when (tab) {
                    MobileTab.Overview -> OverviewPage(current)
                    MobileTab.Apps -> AppsPage(current) { appId ->
                        mutate(appId, JSONObject().put("operation", "unregister_app"))
                    }
                    MobileTab.People -> PeoplePage(
                        current,
                        onConnect = { localError = null; connectionStatus = null; connectOpen = true },
                        onRespond = { id, accept ->
                            mutate(request = JSONObject().apply {
                                put("operation", "respond_to_connection")
                                put("request_id", id)
                                put("accept", accept)
                            })
                        },
                        onDisconnect = { publicKey ->
                            mutate(request = JSONObject().apply {
                                put("operation", "disconnect")
                                put("public_key", publicKey)
                            })
                        },
                        onDeleteGroup = { groupId ->
                            mutate(request = JSONObject().apply {
                                put("operation", "delete_group")
                                put("group_id", groupId)
                            })
                        },
                    )
                    MobileTab.Tunnels -> TunnelsPage(current) { appId, tunnelId ->
                        mutate(appId, JSONObject().apply {
                            put("operation", "remove_tunnel")
                            put("tunnel_id", tunnelId)
                        })
                    }
                    MobileTab.Account -> AccountPage(
                        identity = identity,
                        snapshot = current,
                        themeMode = themeMode,
                        onThemeMode = onThemeMode,
                        onPolicy = { policy ->
                            mutate(request = JSONObject().apply {
                                put("operation", "set_connection_policy")
                                put("policy", policy)
                            })
                        },
                        onAddDevice = addDevice@{
                            if (operationRunning) return@addDevice
                            operationRunning = true
                            localError = null
                            scope.launch {
                                try {
                                    nativeResult {
                                        providerLock.withLock {
                                            withContext(Dispatchers.IO) {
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
                                        }
                                    }.onSuccess { invitePayload = it }
                                        .onFailure { localError = it.message ?: "Could not create invite" }
                                } finally {
                                    operationRunning = false
                                }
                            }
                        },
                        onRevokeDevice = { id ->
                            mutate(request = JSONObject().apply {
                                put("operation", "revoke_device")
                                put("device_id", id)
                            })
                        },
                        onRespond = { id, accept ->
                            mutate(request = JSONObject().apply {
                                put("operation", "respond_to_connection")
                                put("request_id", id)
                                put("accept", accept)
                            })
                        },
                        onRespondDevicePairing = { id, accept ->
                            mutate(request = JSONObject().apply {
                                put("operation", "respond_to_device_pairing")
                                put("request_id", id)
                                put("accept", accept)
                            })
                        },
                        onExport = { secretOpen = true },
                        onLogout = { if (!operationRunning) onLogout() },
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
                InlineError(error, onClearError)
                InlineError(localError) { localError = null }
                InlineError(refreshError) { refreshError = null }
                if (operationRunning) {
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        CircularProgressIndicator(Modifier.size(20.dp), strokeWidth = 2.dp)
                        Spacer(Modifier.width(10.dp))
                        Text("Applying change…")
                    }
                }
                connectionStatus?.let { Text(it, color = MaterialTheme.colorScheme.primary) }
                Spacer(Modifier.height(12.dp))
            }
        }
    }
    if (connectOpen) ConnectDialog(
        operationRunning = operationRunning,
        externalError = localError,
        onDismiss = { connectOpen = false },
        onConnect = { publicKey ->
            mutate(request = JSONObject().apply {
                put("operation", "connect")
                put("public_key", publicKey)
            })
        },
    )
    if (secretOpen) SecretDialog(onDismiss = { secretOpen = false })
    invitePayload?.let { payload ->
        DeviceInviteDialog(payload = payload, onDismiss = { invitePayload = null })
    }
}

private fun org.json.JSONArray.objects(): List<JSONObject> =
    (0 until length()).mapNotNull { optJSONObject(it) }

private fun JSONObject.array(name: String): List<JSONObject> =
    optJSONArray(name)?.objects().orEmpty()

private fun softKey(value: String): String = value.chunked(8).joinToString("\u200B")

@Composable
private fun ConnectDialog(
    operationRunning: Boolean,
    externalError: String?,
    onDismiss: () -> Unit,
    onConnect: (String) -> Unit,
) {
    var publicKey by remember { mutableStateOf("") }
    var validationError by remember { mutableStateOf<String?>(null) }
    AlertDialog(
        onDismissRequest = { if (!operationRunning) onDismiss() },
        title = { Text("Connect to an account") },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState())) {
                OutlinedTextField(
                    value = publicKey,
                    onValueChange = { publicKey = it.trim(); validationError = null },
                    enabled = !operationRunning,
                    label = { Text("Public connection ID") },
                    isError = validationError != null || externalError != null,
                    supportingText = { (validationError ?: externalError)?.let { Text(it) } },
                    modifier = Modifier.fillMaxWidth(),
                )
            }
        },
        confirmButton = {
            Button(enabled = !operationRunning, onClick = {
                if (publicKey.length != 64 || publicKey.any { it !in "0123456789abcdefABCDEF" }) {
                    validationError = "Enter the 64-character public connection ID"
                } else {
                    onConnect(publicKey.lowercase())
                }
            }) { Text(if (operationRunning) "Sending…" else "Send request") }
        },
        dismissButton = {
            TextButton(enabled = !operationRunning, onClick = onDismiss) { Text("Cancel") }
        },
    )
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
        elevation = CardDefaults.cardElevation(defaultElevation = 2.dp),
    ) {
        Column(Modifier.padding(14.dp)) {
            Text(value.toString(), style = MaterialTheme.typography.headlineSmall)
            Text(label, style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
    }
}

@Composable
private fun OverviewPage(snapshot: JSONObject) {
    Spacer(Modifier.height(2.dp))
    Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(10.dp)) {
        Metric("Apps", snapshot.array("apps").size, Modifier.weight(1f))
        Metric("People", snapshot.array("people").size, Modifier.weight(1f))
    }
    Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(10.dp)) {
        Metric("Drives", snapshot.array("resources").count { it.optString("kind") == "hyperdrive" }, Modifier.weight(1f))
        Metric("Tunnels", snapshot.array("tunnels").size, Modifier.weight(1f))
    }
    SectionTitle("Connection")
    InfoCard("Provider", "Active in background")
    InfoCard("Linked devices", snapshot.array("devices").count { !it.optBoolean("revoked") }.toString())
    InfoCard("Pending requests", snapshot.array("connection_requests").count { it.optBoolean("incoming") }.toString())
}

@Composable
private fun InfoCard(title: String, subtitle: String, action: (@Composable () -> Unit)? = null) {
    Card(
        modifier = Modifier.fillMaxWidth(),
        colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow),
        elevation = CardDefaults.cardElevation(defaultElevation = 1.dp),
    ) {
        Row(
            Modifier.fillMaxWidth().padding(14.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Column(Modifier.weight(1f)) {
                Text(title, style = MaterialTheme.typography.titleSmall)
                if (subtitle.isNotBlank()) {
                    Text(subtitle, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
            }
            action?.invoke()
        }
    }
}

@Composable
private fun AppsPage(snapshot: JSONObject, onDelete: (String) -> Unit) {
    val resources = snapshot.array("resources")
    if (snapshot.array("apps").isEmpty()) Text("Apps register themselves when they first use Centeral.")
    snapshot.array("apps").forEach { app ->
        val appId = app.optString("id")
        SectionTitle(app.optString("display_name", appId))
        InfoCard(appId, app.optJSONArray("protocols")?.length()?.let { "$it protocols" }.orEmpty()) {
            TextButton(onClick = { onDelete(appId) }) { Text("Remove") }
        }
        resources.filter { it.optJSONObject("key")?.optString("app_id") == appId }.forEach { resource ->
            val kind = resource.optString("kind").replace('_', ' ')
            val id = resource.optJSONObject("key")?.optString("resource_id").orEmpty()
            InfoCard(resource.optString("display_name", id), "$kind · $id")
        }
    }
}

@Composable
private fun PeoplePage(
    snapshot: JSONObject,
    onConnect: () -> Unit,
    onRespond: (String, Boolean) -> Unit,
    onDisconnect: (String) -> Unit,
    onDeleteGroup: (String) -> Unit,
) {
    Button(onClick = onConnect, modifier = Modifier.fillMaxWidth()) { Text("Connect to an account") }
    val requests = snapshot.array("connection_requests").filter { it.optBoolean("incoming") }
    if (requests.isNotEmpty()) SectionTitle("Requests")
    requests.forEach { request ->
        InfoCard(softKey(request.optString("public_key")), request.optString("message", "Connection request")) {
            Row {
                TextButton(onClick = { onRespond(request.optString("id"), false) }) { Text("Decline") }
                Button(onClick = { onRespond(request.optString("id"), true) }) { Text("Accept") }
            }
        }
    }
    SectionTitle("Groups")
    snapshot.array("groups").forEach { group ->
        val count = group.optJSONArray("members")?.length() ?: 0
        InfoCard(group.optString("name"), "$count members") {
            TextButton(onClick = { onDeleteGroup(group.optString("id")) }) { Text("Delete") }
        }
    }
    SectionTitle("Connections")
    snapshot.array("people").forEach { person ->
        val key = person.optString("public_key")
        InfoCard(person.optString("display_name").ifBlank { softKey(key) }, person.optString("status")) {
            TextButton(onClick = { onDisconnect(key) }) { Text("Remove") }
        }
    }
    snapshot.array("connection_requests").filter { !it.optBoolean("incoming") }.forEach { request ->
        InfoCard(softKey(request.optString("public_key")), "Connection request pending")
    }
}

@Composable
private fun TunnelsPage(snapshot: JSONObject, onClose: (String, String) -> Unit) {
    val tunnels = snapshot.array("tunnels")
    if (tunnels.isEmpty()) Text("Apps have not exposed any services.", color = MaterialTheme.colorScheme.onSurfaceVariant)
    tunnels.forEach { tunnel ->
        val allowed = tunnel.optJSONArray("allowed")?.objects().orEmpty().joinToString { target ->
            when (target.optString("type")) {
                "device" -> "your device"
                "group" -> target.optString("group_id")
                else -> target.optString("public_key").take(12)
            }
        }.ifBlank { "No external access" }
        InfoCard(
            tunnel.optString("display_name"),
            "${tunnel.optString("transport").uppercase()} · ${tunnel.optString("host")}:${tunnel.optInt("port")}\nAccess: $allowed",
        ) {
            TextButton(onClick = {
                onClose(tunnel.optString("owner_app"), tunnel.optString("id"))
            }) { Text("Close") }
        }
    }
}

@Composable
private fun AccountPage(
    identity: Identity,
    snapshot: JSONObject,
    themeMode: ThemeMode,
    onThemeMode: (ThemeMode) -> Unit,
    onPolicy: (String) -> Unit,
    onAddDevice: () -> Unit,
    onRevokeDevice: (String) -> Unit,
    onRespond: (String, Boolean) -> Unit,
    onRespondDevicePairing: (String, Boolean) -> Unit,
    onExport: () -> Unit,
    onLogout: () -> Unit,
    onCopy: (String) -> Unit,
    debugConfirmLogout: Boolean = false,
) {
    var search by rememberSaveable { mutableStateOf("") }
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
        listOf("open" to "Open", "mutual" to "Restricted").forEach { (value, label) ->
            androidx.compose.material3.FilterChip(
                selected = snapshot.optString("connection_policy") == value,
                onClick = { onPolicy(value) },
                label = { Text(label) },
            )
        }
    }
    SectionTitle("Devices")
    snapshot.array("device_pairing_requests").forEach { request ->
        InfoCard(
            request.optString("device_name"),
            request.optString("platform") + " · Wants to join",
        ) {
            Row {
                TextButton(onClick = { onRespondDevicePairing(request.optString("id"), false) }) {
                    Text("Decline")
                }
                Button(onClick = { onRespondDevicePairing(request.optString("id"), true) }) {
                    Text("Approve")
                }
            }
        }
    }
    snapshot.array("devices").filter { !it.optBoolean("revoked") }.forEach { device ->
        InfoCard(
            device.optString("name") + if (device.optBoolean("current")) " · This device" else "",
            device.optString("platform"),
        ) {
            if (!device.optBoolean("current")) {
                TextButton(onClick = { onRevokeDevice(device.optString("id")) }) { Text("Remove") }
            }
        }
    }
    Button(onClick = onAddDevice, modifier = Modifier.fillMaxWidth()) { Text("Add another device") }
    SectionTitle("Connection requests")
    OutlinedTextField(
        value = search,
        onValueChange = { search = it },
        label = { Text("Search requests") },
        modifier = Modifier.fillMaxWidth(),
        singleLine = true,
    )
    val matching = snapshot.array("connection_requests").filter {
        it.optBoolean("incoming") && (search.isBlank() || it.optString("public_key").contains(search, true))
    }
    if (matching.isEmpty()) Text("No matching requests", color = MaterialTheme.colorScheme.onSurfaceVariant)
    matching.forEach { request ->
        InfoCard(softKey(request.optString("public_key")), request.optString("message")) {
            Row {
                TextButton(onClick = { onRespond(request.optString("id"), false) }) { Text("Decline") }
                Button(onClick = { onRespond(request.optString("id"), true) }) { Text("Accept") }
            }
        }
    }
    OutlinedButton(onClick = onExport, modifier = Modifier.fillMaxWidth()) { Text("Export recovery key") }
    OutlinedButton(
        onClick = { logoutConfirmationOpen = true },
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
                        logoutConfirmationOpen = false
                        onLogout()
                    },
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

@Composable
private fun DeviceInviteDialog(payload: String, onDismiss: () -> Unit) {
    SensitiveScreenGuard()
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
                }
            }
        },
        confirmButton = { Button(onClick = onDismiss) { Text("Done") } },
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
private fun SecretDialog(onDismiss: () -> Unit) {
    SensitiveScreenGuard()
    val context = LocalContext.current
    var secret by remember { mutableStateOf<String?>(null) }
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text("Recovery key") },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState())) {
                Text("Anyone with this key controls your account.")
                Spacer(Modifier.height(12.dp))
                if (secret == null) {
                    OutlinedButton(onClick = { secret = RustBridge.nativeExportSecret() }) {
                        Text("Reveal key")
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
            }
        },
        confirmButton = {
            if (secret != null && Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                Button(onClick = {
                    val value = secret.orEmpty()
                    val expectedDigest = recoveryClipboardDigest(value)
                    val clipboard = context.getSystemService(ClipboardManager::class.java)
                    val clip = ClipData.newPlainText("Centeral recovery key", value)
                    clip.description.extras = PersistableBundle().apply {
                        putBoolean(CLIPBOARD_IS_SENSITIVE, true)
                    }
                    clipboard.setPrimaryClip(clip)
                    Handler(Looper.getMainLooper()).postDelayed({
                        runCatching {
                            val current = clipboard.primaryClip
                            if (clipboardStillContainsRecoveryKey(current, expectedDigest)) {
                                clipboard.clearPrimaryClip()
                            }
                        }
                    }, RECOVERY_CLIPBOARD_CLEAR_DELAY_MS)
                    onDismiss()
                }) { Text("Copy") }
            }
        },
        dismissButton = { TextButton(onClick = onDismiss) { Text("Close") } },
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
