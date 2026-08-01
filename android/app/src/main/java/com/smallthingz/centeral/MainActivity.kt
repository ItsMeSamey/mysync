package com.smallthingz.centeral

import android.app.Activity
import android.os.Build
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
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
import androidx.compose.foundation.layout.weight
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.ContentCopy
import androidx.compose.material.icons.outlined.Key
import androidx.compose.material.icons.outlined.Logout
import androidx.compose.material.icons.outlined.QrCodeScanner
import androidx.compose.material.icons.outlined.Security
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.dynamicDarkColorScheme
import androidx.compose.material3.dynamicLightColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.graphics.Color
import androidx.compose.foundation.Canvas
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalClipboardManager
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalInspectionMode
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.google.android.gms.codescanner.GmsBarcodeScannerOptions
import com.google.android.gms.codescanner.GmsBarcodeScanning
import com.google.mlkit.vision.barcode.common.Barcode
import com.google.zxing.BarcodeFormat
import com.google.zxing.qrcode.QRCodeWriter
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.json.JSONObject

private const val PROVIDER_APP_ID = "com.smallthingz.centeral.android"

private fun providerRequest(request: JSONObject): JSONObject =
    JSONObject(RustBridge.nativeRequest(PROVIDER_APP_ID, request.toString()))

private data class Identity(val authenticated: Boolean, val publicId: String = "")

private fun parseIdentity(json: String): Identity {
    val objectValue = JSONObject(json)
    return Identity(
        authenticated = objectValue.optBoolean("authenticated"),
        publicId = objectValue.optString("public_id"),
    )
}

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContent { CenteralTheme { CenteralApp(filesDir.absolutePath) } }
    }
}

@Composable
private fun CenteralTheme(content: @Composable () -> Unit) {
    val context = LocalContext.current
    val dark = androidx.compose.foundation.isSystemInDarkTheme()
    val colors = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S && !LocalInspectionMode.current) {
        if (dark) dynamicDarkColorScheme(context) else dynamicLightColorScheme(context)
    } else if (dark) darkColorScheme() else lightColorScheme()
    MaterialTheme(colorScheme = colors, content = content)
}

@Composable
private fun CenteralApp(filesDir: String) {
    var identity by remember { mutableStateOf<Identity?>(null) }
    var error by remember { mutableStateOf<String?>(null) }
    val scope = rememberCoroutineScope()

    fun runNative(operation: () -> String) {
        error = null
        scope.launch {
            runCatching { withContext(Dispatchers.IO) { parseIdentity(operation()) } }
                .onSuccess { identity = it }
                .onFailure { error = it.message ?: "Something went wrong" }
        }
    }

    LaunchedEffect(filesDir) {
        runCatching { withContext(Dispatchers.IO) { parseIdentity(RustBridge.nativeBootstrap(filesDir)) } }
            .onSuccess { identity = it }
            .onFailure { error = it.message ?: "Centeral could not start"; identity = Identity(false) }
    }

    AnimatedContent(targetState = identity, label = "account") { current ->
        when {
            current == null -> Box(Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
                CircularProgressIndicator()
            }
            current.authenticated -> AccountScreen(
                identity = current,
                error = error,
                onClearError = { error = null },
                onLogout = { runNative(RustBridge::nativeLogout) },
            )
            else -> OnboardingScreen(
                error = error,
                onClearError = { error = null },
                onCreate = { runNative(RustBridge::nativeCreateAccount) },
                onRestore = { secret -> runNative { RustBridge.nativeRestoreAccount(secret) } },
            )
        }
    }
}

@Composable
private fun OnboardingScreen(
    error: String?,
    onClearError: () -> Unit,
    onCreate: () -> Unit,
    onRestore: (String) -> Unit,
) {
    var restoreOpen by remember { mutableStateOf(false) }
    var joinOpen by remember { mutableStateOf(false) }
    Box(Modifier.fillMaxSize().padding(24.dp), contentAlignment = Alignment.Center) {
        Column(Modifier.fillMaxWidth(), horizontalAlignment = Alignment.CenterHorizontally) {
            Icon(Icons.Outlined.Security, null, tint = MaterialTheme.colorScheme.primary)
            Spacer(Modifier.height(18.dp))
            Text("Centeral", style = MaterialTheme.typography.headlineMedium)
            Text("One account. Every device.", color = MaterialTheme.colorScheme.onSurfaceVariant)
            Spacer(Modifier.height(36.dp))
            Button(onClick = onCreate, modifier = Modifier.fillMaxWidth()) { Text("Create account") }
            Spacer(Modifier.height(10.dp))
            OutlinedButton(onClick = { joinOpen = true }, modifier = Modifier.fillMaxWidth()) {
                Icon(Icons.Outlined.QrCodeScanner, null)
                Spacer(Modifier.width(8.dp))
                Text("Connect to a device")
            }
            TextButton(onClick = { restoreOpen = true }) { Text("Restore with recovery key") }
            InlineError(error, onClearError)
        }
    }
    if (restoreOpen) RecoveryDialog(onDismiss = { restoreOpen = false }, onRestore = onRestore)
    if (joinOpen) DeviceScanDialog(onDismiss = { joinOpen = false })
}

@Composable
private fun RecoveryDialog(onDismiss: () -> Unit, onRestore: (String) -> Unit) {
    var secret by remember { mutableStateOf("") }
    var localError by remember { mutableStateOf<String?>(null) }
    AlertDialog(
        onDismissRequest = onDismiss,
        icon = { Icon(Icons.Outlined.Key, null) },
        title = { Text("Restore account") },
        text = {
            Column {
                OutlinedTextField(
                    value = secret,
                    onValueChange = { secret = it.trim(); localError = null },
                    label = { Text("Recovery key") },
                    isError = localError != null,
                    supportingText = { localError?.let { Text(it) } },
                    minLines = 2,
                )
            }
        },
        confirmButton = {
            Button(onClick = {
                if (secret.length != 64) localError = "Enter the 64-character key"
                else { onDismiss(); onRestore(secret) }
            }) { Text("Restore") }
        },
        dismissButton = { TextButton(onClick = onDismiss) { Text("Cancel") } },
    )
}

@Composable
private fun DeviceScanDialog(onDismiss: () -> Unit) {
    val context = LocalContext.current
    var invite by remember { mutableStateOf("") }
    var error by remember { mutableStateOf<String?>(null) }
    val scanner = remember {
        val options = GmsBarcodeScannerOptions.Builder()
            .setBarcodeFormats(Barcode.FORMAT_QR_CODE)
            .enableAutoZoom()
            .build()
        GmsBarcodeScanning.getClient(context as Activity, options)
    }
    AlertDialog(
        onDismissRequest = onDismiss,
        icon = { Icon(Icons.Outlined.QrCodeScanner, null) },
        title = { Text("Connect device") },
        text = {
            Column {
                Button(
                    onClick = {
                        scanner.startScan()
                            .addOnSuccessListener { invite = it.rawValue.orEmpty(); error = null }
                            .addOnFailureListener { error = it.message ?: "Could not scan code" }
                    },
                    modifier = Modifier.fillMaxWidth(),
                ) { Text("Scan QR code") }
                Spacer(Modifier.height(12.dp))
                OutlinedTextField(
                    value = invite,
                    onValueChange = { invite = it; error = null },
                    label = { Text("Invite code") },
                    isError = error != null,
                    supportingText = { error?.let { Text(it) } },
                )
            }
        },
        confirmButton = {
            Button(onClick = {
                error = if (invite.isBlank()) "Scan or enter an invite" else
                    "Approve this device from the device that created the invite"
            }) { Text("Request access") }
        },
        dismissButton = { TextButton(onClick = onDismiss) { Text("Cancel") } },
    )
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun AccountScreen(
    identity: Identity,
    error: String?,
    onClearError: () -> Unit,
    onLogout: () -> Unit,
) {
    val clipboard = LocalClipboardManager.current
    var secretOpen by remember { mutableStateOf(false) }
    var invitePayload by remember { mutableStateOf<String?>(null) }
    var localError by remember { mutableStateOf<String?>(null) }
    val scope = rememberCoroutineScope()
    Scaffold(
        topBar = { TopAppBar(title = { Text("Centeral") }) },
    ) { padding ->
        Column(
            Modifier.padding(padding).padding(horizontal = 20.dp).verticalScroll(rememberScrollState()),
            verticalArrangement = Arrangement.spacedBy(14.dp),
        ) {
            Text("Account", style = MaterialTheme.typography.headlineSmall)
            Card(
                colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainer),
                shape = RoundedCornerShape(20.dp),
                elevation = CardDefaults.cardElevation(defaultElevation = 3.dp),
            ) {
                Column(Modifier.padding(18.dp)) {
                    Text("Public ID", style = MaterialTheme.typography.labelLarge)
                    Spacer(Modifier.height(8.dp))
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Text(
                            identity.publicId,
                            modifier = Modifier.weight(1f),
                            fontFamily = FontFamily.Monospace,
                            maxLines = 3,
                            overflow = TextOverflow.MiddleEllipsis,
                        )
                        IconButton(onClick = { clipboard.setText(AnnotatedString(identity.publicId)) }) {
                            Icon(Icons.Outlined.ContentCopy, "Copy public ID")
                        }
                    }
                }
            }
            Button(onClick = {
                scope.launch {
                    runCatching {
                        withContext(Dispatchers.IO) {
                            val response = providerRequest(JSONObject().apply {
                                put("operation", "create_device_invite")
                                put("expires_in_ms", 600_000)
                            })
                            val invite = response.getJSONObject("data")
                            JSONObject().apply {
                                put("type", "centeral_device_invite")
                                put("account_public_key", invite.getString("account_public_key"))
                                put("code", invite.getString("code"))
                                put("expires_at", invite.getLong("expires_at"))
                            }.toString()
                        }
                    }.onSuccess { invitePayload = it }
                        .onFailure { localError = it.message ?: "Could not create invite" }
                }
            }, modifier = Modifier.fillMaxWidth()) {
                Text("Add another device")
            }
            OutlinedButton(onClick = { secretOpen = true }, modifier = Modifier.fillMaxWidth()) {
                Icon(Icons.Outlined.Key, null)
                Spacer(Modifier.width(8.dp))
                Text("Export recovery key")
            }
            TextButton(onClick = onLogout, modifier = Modifier.align(Alignment.End)) {
                Icon(Icons.Outlined.Logout, null)
                Spacer(Modifier.width(8.dp))
                Text("Log out")
            }
            InlineError(error, onClearError)
            InlineError(localError) { localError = null }
            Spacer(Modifier.height(16.dp))
        }
    }
    if (secretOpen) SecretDialog(onDismiss = { secretOpen = false })
    invitePayload?.let { payload ->
        DeviceInviteDialog(payload = payload, onDismiss = { invitePayload = null })
    }
}

@Composable
private fun DeviceInviteDialog(payload: String, onDismiss: () -> Unit) {
    val code = remember(payload) { JSONObject(payload).getString("code") }
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text("Add device") },
        text = {
            Column(horizontalAlignment = Alignment.CenterHorizontally) {
                CenteralQrCode(payload)
                Spacer(Modifier.height(12.dp))
                Text(code, fontFamily = FontFamily.Monospace)
                Text("Expires in 10 minutes", color = MaterialTheme.colorScheme.onSurfaceVariant)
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
    val clipboard = LocalClipboardManager.current
    var secret by remember { mutableStateOf<String?>(null) }
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text("Recovery key") },
        text = {
            Column {
                Text("Anyone with this key controls your account.")
                Spacer(Modifier.height(12.dp))
                if (secret == null) {
                    OutlinedButton(onClick = { secret = RustBridge.nativeExportSecret() }) {
                        Text("Reveal key")
                    }
                } else {
                    Text(secret.orEmpty(), fontFamily = FontFamily.Monospace)
                }
            }
        },
        confirmButton = {
            if (secret != null) Button(onClick = {
                clipboard.setText(AnnotatedString(secret.orEmpty()))
                onDismiss()
            }) { Text("Copy") }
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
