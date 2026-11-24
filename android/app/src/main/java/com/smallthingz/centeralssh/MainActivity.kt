package com.smallthingz.centeralssh

import android.Manifest
import android.content.pm.PackageManager
import android.os.Build
import android.content.Intent
import android.content.ClipData
import android.content.ClipboardManager
import android.net.Uri
import android.provider.Settings
import android.os.Bundle
import android.os.PersistableBundle
import android.util.Log
import androidx.activity.ComponentActivity
import androidx.activity.compose.BackHandler
import androidx.activity.compose.setContent
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.lifecycle.ViewModelProvider
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.focusable
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.ArrowBack
import androidx.compose.material.icons.outlined.Info
import androidx.compose.material.icons.outlined.Refresh
import androidx.compose.material.icons.outlined.Terminal
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.zIndex
import com.smallthingz.centeralssh.ui.theme.CenteralSshTheme

internal data class ExposureDialogControls(
    val edit: ((String) -> Unit)?,
    val dismiss: (() -> Unit)?,
    val submit: (() -> Unit)?,
    val publishing: Boolean,
)

// Only this dialog's accepted request owns its draft; unrelated host recovery does not.
// Retained callbacks recheck ownership before the next composition receives busy state.
internal fun exposureDialogControls(
    requestedExposeName: String?,
    currentRequest: () -> String?,
    currentName: () -> String,
    onValidationError: (String?) -> Unit,
    onEdit: (String) -> Unit,
    onDismiss: () -> Unit,
    onSubmit: (String) -> Unit,
): ExposureDialogControls = ExposureDialogControls(
    edit = if (requestedExposeName == null) {
        { value -> if (currentRequest() == null) {
            onValidationError(null)
            onEdit(value)
        } }
    } else null,
    dismiss = if (requestedExposeName == null) {
        { if (currentRequest() == null) {
            onValidationError(null)
            onDismiss()
        } }
    } else null,
    submit = if (requestedExposeName == null) {
        { if (currentRequest() == null) {
            val name = currentName().trim().ifBlank { "Android Shell" }
            val validationError = shellExposureNameError(name)
            onValidationError(validationError)
            if (validationError == null) onSubmit(name)
        } }
    } else null,
    publishing = requestedExposeName != null,
)


class MainActivity : ComponentActivity() {
    private val terminalModel by lazy { ViewModelProvider(this)[TerminalScreenModel::class.java] }
    private val commandEditorHost = Any()
    private var commandEditorResumed by mutableStateOf(false)
    private var commandEditorWindowFocused by mutableStateOf(false)
    private var providerAvailable by mutableStateOf(false)
    private var providerGranted by mutableStateOf(false)

    private fun refreshProviderAccess() {
        providerAvailable = CenteralAccess.isAvailable(this)
        providerGranted = CenteralAccess.isGranted(this)
        if (!providerAvailable || !providerGranted) {
            terminalModel.accessLost()
            ShellPublication.accessLost()
        }
    }

    override fun onResume() {
        super.onResume()
        refreshProviderAccess()
        terminalModel.editorFocus.resumeHost(commandEditorHost)
        commandEditorResumed = true
    }

    override fun onPause() {
        // Freeze intent before lifecycle teardown can hide the IME or blur the old field.
        terminalModel.editorFocus.pauseHost(commandEditorHost, isChangingConfigurations)
        commandEditorResumed = false
        super.onPause()
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        terminalModel.editorFocus.windowFocusChanged(commandEditorHost, hasFocus)
        commandEditorWindowFocused = hasFocus
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        terminalModel.editorFocus.attachHost(commandEditorHost)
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
                accessError = "Could not request ${BuildConfig.CENTERAL_PROVIDER_NAME} access. Retry or use App settings."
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

        Scaffold(topBar = { TopAppBar(title = { Text(BuildConfig.APP_DISPLAY_NAME) }) }) { inset ->
            Column(
                Modifier.padding(inset).verticalScroll(rememberScrollState()).padding(24.dp),
                verticalArrangement = Arrangement.spacedBy(16.dp),
            ) {
                Text(
                    if (providerAvailable) "${BuildConfig.CENTERAL_PROVIDER_NAME} access needed" else "${BuildConfig.CENTERAL_PROVIDER_NAME} is required",
                    style = MaterialTheme.typography.headlineSmall,
                )
                Text(
                    if (!providerAvailable) "Install and open ${BuildConfig.CENTERAL_PROVIDER_NAME}, then return here and retry."
                    else if (denied) "Access was denied. Grant access to find remote shells and expose this device."
                    else "Grant ${BuildConfig.CENTERAL_PROVIDER_NAME} access to find remote shells and expose this device.",
                )
                accessError?.let {
                    Text(it, color = MaterialTheme.colorScheme.error,
                        modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite })
                }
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
                    accessError = if (!providerAvailable) "${BuildConfig.CENTERAL_PROVIDER_NAME} is not installed or its provider is unavailable." else null
                }) { Text("Retry") }
                if (requesting) LinearProgressIndicator(Modifier.fillMaxWidth())
            }
        }
    }

    @OptIn(ExperimentalMaterial3Api::class, ExperimentalLayoutApi::class)
    @Composable
    private fun App() {
        val model = terminalModel
        val screen = model.screen
        val hosts by screen.hosts
        val selected by screen.selected
        val loading by screen.loading
        val error by screen.error
        val terminalPanes by screen.panes
        val terminalForward = terminalPanes.displayed
        val terminalClosed = terminalPanes.displayedClosed
        var exposing by rememberSaveable { mutableStateOf(false) }
        var restartingExposure by rememberSaveable { mutableStateOf(false) }
        var requestedExposeName by rememberSaveable { mutableStateOf<String?>(null) }
        var exposeName by rememberSaveable { mutableStateOf("") }
        var exposeNameError by rememberSaveable { mutableStateOf<String?>(null) }
        val notifications = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { }
        val publications = remember { ShellPublication.get(applicationContext) }
        var publication by remember { mutableStateOf(publications.snapshot()) }
        val busy = loading || publication.busy
        val displayError = screen.feedbackError ?: publication.error
        val localServiceId = publication.service?.id
        val hasEnabledExposure = publication.service?.enabled == true
        val ownerConfirmationFocus = remember { FocusRequester() }
        val published = if (publication.ready) "System shell ready through Centeral"
            else if (publication.service?.enabled == false) "Removal pending; retry Stop exposing"
            else if (localServiceId != null) "System shell availability is not confirmed"
            else null
        DisposableEffect(publications) {
            val unsubscribe = publications.observe { publication = it }
            publications.restore(CenteralAccess.isReady(applicationContext))
            onDispose { unsubscribe() }
        }
        LaunchedEffect(publication.version, requestedExposeName) {
            requestedExposeName?.let { requestedName ->
                // Observer delivery may lag the request accepted by the controller.
                val current = publications.snapshot()
                if (!current.busy) {
                    requestedExposeName = null
                    if (current.ready && current.service?.name == requestedName) exposing = false
                }
            }
        }
        fun isBusy(): Boolean {
            if (!CenteralAccess.isReady(applicationContext)) {
                refreshProviderAccess()
                return true
            }
            return loading || publications.snapshot().busy
        }

        val exposureControls = exposureDialogControls(
            requestedExposeName, { requestedExposeName },
            currentName = { exposeName },
            onValidationError = { exposeNameError = it },
            onEdit = { exposeName = it },
            onDismiss = {
                requestedExposeName = null
                exposing = false
            },
            onSubmit = { name ->
                if (!isBusy() && !publications.snapshot().needsOwnerConfirmation) {
                    screen.clearFeedback()
                    requestedExposeName = if (publications.expose(name)) name else null
                    if (requestedExposeName != null && Build.VERSION.SDK_INT >= 33 &&
                        checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED) {
                        // Hosting still follows Android's foreground-service rules if notifications are declined.
                        runCatching { notifications.launch(Manifest.permission.POST_NOTIFICATIONS) }
                    }
                }
            },
        )

        fun stopExposure() {
            requestedExposeName = null
            exposing = false
            screen.clearFeedback()
            publications.stopExposing()
        }

        fun requestOwnerConfirmation() {
            if (!isBusy()) {
                exposing = false
                requestedExposeName = null
                screen.clearFeedback()
                publications.requestOwnerConfirmation()
            }
        }

        fun dismissOwnerConfirmation() {
            if (publications.dismissOwnerConfirmation()) {
                runCatching { ownerConfirmationFocus.requestFocus() }
            }
        }

        fun closeTerminal() { screen.closeTerminal() }

        fun reconnectTerminal(forwardId: String) {
            if (!isBusy()) screen.reconnect(forwardId)
        }

        fun refresh() {
            if (!isBusy() && terminalForward == null) model.refresh()
        }

        LaunchedEffect(model) { model.ensureDiscovery() }

        BackHandler(enabled = terminalForward != null || selected != null) { closeTerminal() }
        if (terminalForward != null) {
            Box(Modifier.fillMaxSize().safeDrawingPadding().imePadding()) {
                ManagedTerminalContent(
                    model, commandEditorHost, commandEditorResumed, commandEditorWindowFocused,
                    busy, displayError, ::closeTerminal, ::reconnectTerminal,
                    Modifier.fillMaxSize(),
                )
            }
            return
        }

        Scaffold(
            topBar = {
                TopAppBar(
                    title = {
                        Row(horizontalArrangement = Arrangement.spacedBy(10.dp)) {
                            Icon(Icons.Outlined.Terminal, null, tint = MaterialTheme.colorScheme.primary)
                            Text(BuildConfig.APP_DISPLAY_NAME)
                        }
                    },
                    actions = {
                        TextButton(enabled = !busy, onClick = {
                            if (!isBusy()) {
                                val current = publications.snapshot()
                                restartingExposure = current.service?.enabled == true
                                current.service?.let { exposeName = it.name }
                                requestedExposeName = null
                                exposeNameError = null
                                exposing = true
                            }
                        }) { Text(if (hasEnabledExposure) "Edit exposure" else "Expose") }
                        IconButton(enabled = !busy, onClick = { refresh() }) {
                            Icon(Icons.Outlined.Refresh, "Refresh")
                        }
                    },
                )
            },
        ) { inset ->
            BoxWithConstraints(
                Modifier.padding(inset).consumeWindowInsets(inset).imePadding()
                    .padding(horizontal = 16.dp).fillMaxSize(),
            ) {
                val feedbackMaxHeight = maxHeight / 3
                Column(Modifier.fillMaxSize()) {
                    if (displayError != null || published != null) {
                        val feedbackScroll = key(displayError, published) { rememberScrollState() }
                        Column(
                            Modifier.fillMaxWidth().heightIn(max = feedbackMaxHeight)
                                .verticalScroll(feedbackScroll).focusable()
                                .semantics { liveRegion = LiveRegionMode.Polite }
                                .padding(vertical = 12.dp),
                            verticalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            displayError?.let {
                                Text(it, color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall)
                            }
                            published?.let {
                                Text(it, color = MaterialTheme.colorScheme.primary, style = MaterialTheme.typography.bodySmall)
                            }
                        }
                    }
                    LazyColumn(
                        modifier = Modifier.weight(1f).fillMaxWidth(),
                        verticalArrangement = Arrangement.spacedBy(10.dp),
                        contentPadding = PaddingValues(vertical = 12.dp),
                    ) {
                        item {
                            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                                publication.service?.let { service ->
                                    SelectionContainer {
                                        Text("Service ID\n" + service.id +
                                            (service.owner?.let { "\n\nAccount ID\n" + it.accountId + "\n\nDevice ID\n" + it.deviceId }
                                                ?: "\n\nAccount ownership needs confirmation"),
                                            style = MaterialTheme.typography.bodySmall, fontFamily = FontFamily.Monospace)
                                    }
                                }
                                if (publication.needsOwnerConfirmation) TextButton(
                                    enabled = !busy,
                                    modifier = Modifier.focusRequester(ownerConfirmationFocus),
                                    onClick = ::requestOwnerConfirmation,
                                ) { Text("Confirm account") }
                                if (localServiceId != null) TextButton(onClick = ::stopExposure) { Text("Stop exposing") }
                                if (busy) LinearProgressIndicator(Modifier.fillMaxWidth())
                            }
                        }
                        if (hosts.isEmpty() && !busy && displayError == null) item {
                            Text(
                                "No remote shells yet\n\n" +
                                    "On another device using your Centeral account, open CenteralSSH and expose a shell. " +
                                    "Then tap Refresh here.\n\n" +
                                    "Shells shared with your account also appear here. " +
                                    "Use Expose above to make this device's shell available.",
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                                modifier = Modifier.padding(top = 36.dp),
                            )
                        }
                            items(hosts, key = { "${it.accountId}/${it.deviceId}/${it.serviceId}" }) { host ->
                                var detailsOpen by rememberSaveable(host.accountId, host.deviceId, host.serviceId) {
                                    mutableStateOf(false)
                                }
                                ElevatedCard(
                                    modifier = Modifier.fillMaxWidth(),
                                    elevation = CardDefaults.elevatedCardElevation(defaultElevation = 3.dp),
                                ) {
                                    Column(Modifier.padding(16.dp).fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                                        Text(host.name, style = MaterialTheme.typography.titleMedium)
                                        Text(host.deviceName, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                                        Text(
                                            "Account ${shortHostId(host.accountId)} · Device ${shortHostId(host.deviceId)} · Service ${shortHostId(host.serviceId)}",
                                            style = MaterialTheme.typography.bodySmall,
                                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                                        )
                                        if (detailsOpen) SelectionContainer {
                                            Text(
                                                "Account ID\n${host.accountId}\n\nDevice ID\n${host.deviceId}\n\nService ID\n${host.serviceId}",
                                                style = MaterialTheme.typography.bodySmall,
                                                fontFamily = FontFamily.Monospace,
                                            )
                                        }
                                        Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                                            TextButton(
                                                modifier = Modifier.weight(1f).semantics { stateDescription = if (detailsOpen) "Expanded" else "Collapsed" },
                                                onClick = { detailsOpen = !detailsOpen },
                                            ) { Text(if (detailsOpen) "Hide details" else "Details") }
                                            Button(modifier = Modifier.weight(1f), enabled = !busy && screen.canConnect, onClick = {
                                                if (!isBusy() && screen.canConnect) screen.connect(host)
                                            }) { Text("Connect") }
                                        }
                                    }
                                }
                            }
                    }
                }
            }
        }

        if (exposing) BasicAlertDialog(
            modifier = Modifier.safeDrawingPadding().imePadding(),
            properties = DialogProperties(decorFitsSystemWindows = false),
            onDismissRequest = { exposureControls.dismiss?.invoke() },
        ) {
            Surface(
                modifier = Modifier.fillMaxWidth(),
                shape = AlertDialogDefaults.shape,
                color = AlertDialogDefaults.containerColor,
                contentColor = AlertDialogDefaults.textContentColor,
                tonalElevation = AlertDialogDefaults.TonalElevation,
            ) {
                ProvideTextStyle(MaterialTheme.typography.bodyMedium) {
                    // Keep the field and actions reachable when the keyboard leaves a short viewport.
                    Column(
                        modifier = Modifier.verticalScroll(rememberScrollState()).padding(24.dp),
                        verticalArrangement = Arrangement.spacedBy(16.dp),
                    ) {
                        Text(if (restartingExposure) "Restart exposure" else "Expose this system shell",
                            style = MaterialTheme.typography.headlineSmall,
                            color = AlertDialogDefaults.titleContentColor)
                        Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                            val nameError = exposeNameError
                            OutlinedTextField(
                                exposeName, { exposureControls.edit?.invoke(it) },
                                enabled = exposureControls.edit != null,
                                label = { Text("Name") },
                                singleLine = true,
                                isError = nameError != null,
                                supportingText = if (nameError != null) {
                                    { Text(nameError, modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite }) }
                                } else null,
                            )
                            if (restartingExposure) Text("Restarting closes current shell sessions.")
                            Text("Centeral-authenticated devices connect directly. No username or password.", color = MaterialTheme.colorScheme.onSurfaceVariant)
                            publication.service?.owner?.let { owner ->
                                SelectionContainer {
                                    Text("Account ID\n" + owner.accountId + "\n\nDevice ID\n" + owner.deviceId,
                                        style = MaterialTheme.typography.bodySmall, fontFamily = FontFamily.Monospace)
                                }
                            }
                            if (publication.needsOwnerConfirmation) TextButton(
                                enabled = !busy, onClick = ::requestOwnerConfirmation,
                            ) { Text("Review saved shell account") }
                            displayError?.let {
                                Text(it, color = MaterialTheme.colorScheme.error,
                                    modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite })
                            }
                        }
                        FlowRow(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.spacedBy(8.dp, androidx.compose.ui.Alignment.End),
                            verticalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            if (requestedExposeName != null) {
                                TextButton(onClick = ::stopExposure) { Text("Stop exposing") }
                            } else {
                                TextButton(enabled = exposureControls.dismiss != null, onClick = { exposureControls.dismiss?.invoke() }) { Text("Cancel") }
                            }
                            Button(
                                enabled = exposureControls.submit != null && !busy && !publication.needsOwnerConfirmation,
                                onClick = { exposureControls.submit?.invoke() },
                            ) {
                                Text(if (exposureControls.publishing) {
                                    if (restartingExposure) "Restarting…" else "Publishing…"
                                } else if (restartingExposure) "Restart" else "Expose")
                            }
                        }
                    }
                }
            }
        }

        publication.ownerConfirmation?.let { confirmation ->
            AlertDialog(
                onDismissRequest = ::dismissOwnerConfirmation,
                title = { Text("Confirm saved shell account") },
                text = {
                    Column(Modifier.verticalScroll(rememberScrollState()),
                        verticalArrangement = Arrangement.spacedBy(12.dp)) {
                        Text(if (confirmation.expected.enabled)
                            "Confirming allows this saved shell to be exposed through the account and device shown below."
                        else "Confirming allows removal of this saved shell's advertisement from the account and device shown below. It will stay stopped.")
                        SelectionContainer {
                            Text("Shell\n" + confirmation.expected.name +
                                "\n\nService ID\n" + confirmation.expected.id +
                                "\n\nAccount ID\n" + confirmation.owner.accountId +
                                "\n\nDevice ID\n" + confirmation.owner.deviceId,
                                style = MaterialTheme.typography.bodySmall, fontFamily = FontFamily.Monospace)
                        }
                        publication.error?.let {
                            Text(it, color = MaterialTheme.colorScheme.error,
                                modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite })
                        }
                    }
                },
                dismissButton = {
                    TextButton(enabled = !publication.busy, onClick = ::dismissOwnerConfirmation) { Text("Cancel") }
                },
                confirmButton = {
                    Button(enabled = !publication.busy, onClick = {
                        if (CenteralAccess.isReady(applicationContext)) publications.confirmOwner(confirmation)
                        else refreshProviderAccess()
                    }) { Text(if (publication.busy) "Confirming…" else "Confirm account") }
                },
            )
        }
    }

}
