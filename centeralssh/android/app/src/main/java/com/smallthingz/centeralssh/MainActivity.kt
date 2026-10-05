package com.smallthingz.centeralssh

import android.content.Intent
import android.net.Uri
import android.provider.Settings
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.util.Log
import androidx.activity.ComponentActivity
import androidx.activity.compose.BackHandler
import androidx.activity.compose.setContent
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.ArrowBack
import androidx.compose.material.icons.outlined.Refresh
import androidx.compose.material.icons.outlined.Terminal
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import com.smallthingz.centeralssh.ui.theme.CenteralSshTheme
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

class MainActivity : ComponentActivity() {
    private var providerAvailable by mutableStateOf(false)
    private var providerGranted by mutableStateOf(false)

    private fun refreshProviderAccess() {
        providerAvailable = CenteralAccess.isAvailable(this)
        providerGranted = CenteralAccess.isGranted(this)
    }

    override fun onResume() {
        super.onResume()
        refreshProviderAccess()
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        refreshProviderAccess()
        setContent { CenteralSshTheme { Surface(Modifier.fillMaxSize()) { ProviderAccessGate() } } }
    }

    @OptIn(ExperimentalMaterial3Api::class)
    @Composable
    private fun ProviderAccessGate() {
        var requestedBefore by rememberSaveable { mutableStateOf(false) }
        var requesting by remember { mutableStateOf(false) }
        var denied by rememberSaveable { mutableStateOf(false) }
        var accessError by remember { mutableStateOf<String?>(null) }
        val permission = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) {
            requesting = false
            refreshProviderAccess()
            denied = !providerGranted
        }

        fun requestAccess() {
            refreshProviderAccess()
            if (!providerAvailable || providerGranted || requesting) return
            requestedBefore = true
            requesting = true
            denied = false
            accessError = null
            try {
                permission.launch(CenteralAccess.PERMISSION)
            } catch (failure: Exception) {
                requesting = false
                accessError = "Could not request Centeral access. Retry or use App settings."
                Log.w("CenteralSSH", "Could not request provider permission", failure)
            }
        }

        LaunchedEffect(providerAvailable, providerGranted) {
            if (providerGranted) {
                requestedBefore = true
                requesting = false
                denied = false
            } else if (providerAvailable && !requestedBefore) {
                requestAccess()
            }
        }

        // No client, discovery, publication owner or shell listener is created
        // until the actual platform grant and provider presence are both true.
        if (providerAvailable && providerGranted) {
            App()
            return
        }

        Scaffold(topBar = { TopAppBar(title = { Text("CenteralSSH") }) }) { inset ->
            Column(
                Modifier.padding(inset).padding(24.dp),
                verticalArrangement = Arrangement.spacedBy(16.dp),
            ) {
                Text(
                    if (providerAvailable) "Centeral access needed" else "Centeral is required",
                    style = MaterialTheme.typography.headlineSmall,
                )
                Text(
                    if (!providerAvailable) "Install and open Centeral, then return here and retry."
                    else if (denied) "Access was denied. Grant access to find remote shells and expose this device."
                    else "Grant Centeral access to find remote shells and expose this device.",
                )
                accessError?.let { Text(it, color = MaterialTheme.colorScheme.error) }
                if (providerAvailable) {
                    Button(enabled = !requesting, onClick = { requestAccess() }) { Text("Grant access") }
                    if (requestedBefore && !requesting) {
                        TextButton(onClick = {
                            try {
                                startActivity(Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS)
                                    .setData(Uri.fromParts("package", packageName, null)))
                            } catch (failure: Exception) {
                                accessError = "Could not open app settings. Retry granting access."
                                Log.w("CenteralSSH", "Could not open app settings", failure)
                            }
                        }) { Text("App settings") }
                    }
                }
                TextButton(enabled = !requesting, onClick = {
                    refreshProviderAccess()
                    accessError = if (!providerAvailable) "Centeral is not installed or its provider is unavailable." else null
                }) { Text("Retry") }
                if (requesting) LinearProgressIndicator(Modifier.fillMaxWidth())
            }
        }
    }

    @OptIn(ExperimentalMaterial3Api::class)
    @Composable
    private fun App() {
        val scope = rememberCoroutineScope()
        var hosts by remember { mutableStateOf<List<HostRecord>>(emptyList()) }
        var selected by remember { mutableStateOf<HostRecord?>(null) }
        var loading by remember { mutableStateOf(true) }
        var error by remember { mutableStateOf<String?>(null) }
        var terminalForward by remember { mutableStateOf<LocalForward?>(null) }
        var exposing by remember { mutableStateOf(false) }
        var exposeName by rememberSaveable { mutableStateOf("") }
        val publications = remember { ShellPublication.get(applicationContext) }
        var publication by remember { mutableStateOf(publications.snapshot()) }
        val busy = loading || publication.busy
        val displayError = error ?: publication.error
        val localServiceId = publication.service?.id
        val published = if (publication.ready) "System shell ready through Centeral"
            else if (localServiceId != null) "Exposure pending; retry Expose or Stop exposing"
            else null
        DisposableEffect(publications) {
            val unsubscribe = publications.observe { publication = it }
            publications.restore(CenteralAccess.isReady(applicationContext))
            onDispose { unsubscribe() }
        }
        LaunchedEffect(publication.version) {
            if (!publication.busy && publication.ready) exposing = false
        }
        val handler = remember { Handler(Looper.getMainLooper()) }
        val client = remember { CenteralClient(applicationContext.contentResolver) }
        val connectionOwner = remember {
            TerminalConnectionOwner(
                open = client::open,
                release = client::close,
                dispatch = { action -> handler.post { action() } },
                releaseFailure = { failure ->
                    Log.e("CenteralSSH", "Could not release the forward", failure)
                    handler.post { error = "Could not release the connection: ${failure.message}" }
                },
            )
        }
        DisposableEffect(connectionOwner) { onDispose { connectionOwner.close() } }

        fun isBusy(): Boolean {
            if (!CenteralAccess.isReady(applicationContext)) {
                refreshProviderAccess()
                return true
            }
            return loading || publications.snapshot().busy
        }

        fun closeTerminal() {
            connectionOwner.disconnect()
            terminalForward = null
            selected = null
            loading = false
        }

        fun refresh() {
            if (isBusy() || terminalForward != null) return
            loading = true
            error = null
            scope.launch {
                try {
                    hosts = withContext(Dispatchers.IO) { client.discover() }
                } catch (cancelled: CancellationException) {
                    throw cancelled
                } catch (failure: Exception) {
                    error = failure.message ?: "Could not discover remote shells"
                } finally {
                    loading = false
                }
            }
        }

        LaunchedEffect(Unit) {
            try {
                hosts = withContext(Dispatchers.IO) { client.discover() }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (failure: Exception) {
                error = failure.message ?: "Could not connect to Centeral"
            } finally {
                loading = false
            }
        }

        BackHandler(enabled = terminalForward != null || selected != null) { closeTerminal() }
        if (terminalForward != null) {
            val forward = terminalForward!!
            Scaffold(
                topBar = {
                    TopAppBar(
                        title = { Text(selected?.name ?: "Terminal") },
                        navigationIcon = {
                            IconButton(onClick = { closeTerminal() }) {
                                Icon(Icons.AutoMirrored.Outlined.ArrowBack, "Close")
                            }
                        },
                    )
                },
            ) { inset ->
                Column(Modifier.padding(inset).fillMaxSize()) {
                    displayError?.let {
                        Text(it, color = MaterialTheme.colorScheme.error, modifier = Modifier.padding(12.dp))
                    }
                    Text("Command streams only; job control and full-screen apps are unavailable.",
                        style = MaterialTheme.typography.bodySmall, modifier = Modifier.padding(horizontal = 12.dp, vertical = 4.dp))
                    key(forward.id) {
                        XtermTerminalPane(forward.host, forward.port, Modifier.weight(1f).fillMaxWidth()) { failure ->
                            connectionOwner.disconnect()
                            error = failure?.let { "Connection closed: $it" } ?: "Remote shell closed"
                        }
                    }
                }
            }
            return
        }

        Scaffold(
            topBar = {
                TopAppBar(
                    title = {
                        Row(horizontalArrangement = Arrangement.spacedBy(10.dp)) {
                            Icon(Icons.Outlined.Terminal, null, tint = MaterialTheme.colorScheme.primary)
                            Text("CenteralSSH")
                        }
                    },
                    actions = {
                        TextButton(enabled = !busy, onClick = { exposing = true }) { Text("Expose") }
                        IconButton(enabled = !busy, onClick = { refresh() }) {
                            Icon(Icons.Outlined.Refresh, "Refresh")
                        }
                    },
                )
            },
        ) { inset ->
            Column(Modifier.padding(inset).padding(horizontal = 16.dp)) {
                displayError?.let {
                    Text(it, color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall, modifier = Modifier.padding(vertical = 8.dp))
                }
                published?.let {
                    Text(it, color = MaterialTheme.colorScheme.primary, style = MaterialTheme.typography.bodySmall, modifier = Modifier.padding(vertical = 8.dp))
                }
                if (localServiceId != null) TextButton(enabled = !busy, onClick = {
                    if (!isBusy()) { error = null; publications.stopExposing() }
                }) { Text("Stop exposing") }
                if (busy) LinearProgressIndicator(Modifier.fillMaxWidth())
                if (hosts.isEmpty() && !busy && displayError == null) {
                    Box(Modifier.fillMaxSize()) {
                        Text("No remote shells yet", color = MaterialTheme.colorScheme.onSurfaceVariant, modifier = Modifier.padding(top = 48.dp))
                    }
                } else LazyColumn(
                    verticalArrangement = Arrangement.spacedBy(10.dp),
                    contentPadding = PaddingValues(vertical = 12.dp),
                ) {
                    items(hosts, key = { "${it.accountId}/${it.deviceId}/${it.serviceId}" }) { host ->
                        ElevatedCard(
                            enabled = !busy,
                            onClick = {
                                if (!isBusy() && connectionOwner.connect(host) { result ->
                                    result.onSuccess { terminalForward = it }
                                        .onFailure {
                                            error = it.message ?: "Could not open the shell"
                                            selected = null
                                        }
                                    loading = false
                                }) {
                                    selected = host
                                    loading = true
                                    error = null
                                }
                            },
                            modifier = Modifier.fillMaxWidth(),
                            elevation = CardDefaults.elevatedCardElevation(defaultElevation = 3.dp),
                        ) {
                            Row(Modifier.padding(16.dp).fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween) {
                                Column {
                                    Text(host.name, style = MaterialTheme.typography.titleMedium)
                                    Text(host.deviceName, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                                }
                                Text("Connect", color = MaterialTheme.colorScheme.primary)
                            }
                        }
                    }
                }
            }
        }

        if (exposing) AlertDialog(
            onDismissRequest = { if (!isBusy()) exposing = false },
            title = { Text("Expose this system shell") },
            text = {
                Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                    OutlinedTextField(exposeName, { if (!isBusy()) exposeName = it }, enabled = !busy, label = { Text("Name") }, singleLine = true)
                    Text("Centeral-authenticated devices connect directly. No username or password.", color = MaterialTheme.colorScheme.onSurfaceVariant)
                    displayError?.let { Text(it, color = MaterialTheme.colorScheme.error) }
                }
            },
            dismissButton = { TextButton(enabled = !busy, onClick = { exposing = false }) { Text("Cancel") } },
            confirmButton = {
                Button(enabled = !busy, onClick = {
                    if (!isBusy()) {
                        error = null
                        val name = exposeName.trim().ifBlank { "Android Shell" }
                        publications.expose(name)
                    }
                }) { Text(if (busy) "Publishing…" else "Expose") }
            },
        )
    }

}
