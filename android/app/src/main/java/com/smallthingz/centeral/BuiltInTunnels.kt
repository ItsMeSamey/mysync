package com.smallthingz.centeral

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.relocation.BringIntoViewRequester
import androidx.compose.foundation.relocation.bringIntoViewRequester
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.onFocusChanged
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.disabled
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.unit.IntSize
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.delay

@Composable
internal fun PersistentTunnelCard(
    forward: PersistentTunnelView,
    actionsEnabled: Boolean,
    onClose: () -> Unit,
) {
    TunnelCard {
        val udp = forward.transport == "udp"
        Text(forward.name, style = MaterialTheme.typography.titleMedium)
        Text(if (udp) "UDP · Local port" else "TCP · Local listener",
            style = MaterialTheme.typography.labelMedium)
        Text(when (forward.phase) {
            "open" -> if (udp) "Ready for local UDP clients" else "Listening for local connections"
            "pending" -> if (udp) "Opening UDP port" else "Opening listener"
            "closing" -> if (udp) "Finishing local UDP cleanup" else "Finishing connection cleanup"
            "interrupted" -> if (udp) "Original UDP cleanup is unresolved" else "Original listener cleanup is unresolved"
            else -> if (udp) "UDP port outcome needs recovery" else "Listener outcome needs recovery"
        }, color = MaterialTheme.colorScheme.onSurfaceVariant)
        if (forward.host != null && forward.port != null) {
            SelectionContainer { Text(forward.host + ":" + forward.port, fontFamily = FontFamily.Monospace) }
            Text(if (udp) "Use this loopback address in a local UDP client. Other apps on this device can also send to it."
                else "This address accepts repeated TCP connections. Each connection checks access to the remote service.",
                style = MaterialTheme.typography.bodySmall)
        }
        Text(if (udp) "${forward.activeConnections} active clients · ${forward.acceptedConnections} clients admitted"
            else "${forward.activeConnections} active · ${forward.acceptedConnections} accepted",
            style = MaterialTheme.typography.bodySmall)
        if (forward.cleanupConnections > 0) Text(if (udp) "${forward.cleanupConnections} UDP client(s) still need cleanup."
            else "${forward.cleanupConnections} connection(s) still need cleanup.", style = MaterialTheme.typography.bodySmall)
        if (udp) Text("Stop closes this local port. It does not stop the service on the other device.",
            style = MaterialTheme.typography.bodySmall)
        TextButton(onClick = onClose, enabled = actionsEnabled) {
            Text(if (forward.phase != "open") "Retry cleanup" else if (udp) "Stop local UDP port" else "Close listener")
        }
        forward.recordedError?.trim()?.takeIf { it.isNotEmpty() }?.let { error ->
            val detail = if (error == "TCP admission cancelled") "Connection setup was cancelled" else error
            Text("Recorded connection issue · $detail", modifier = Modifier.fillMaxWidth(),
                color = MaterialTheme.colorScheme.onSurfaceVariant, style = MaterialTheme.typography.bodySmall)
        }
    }
}

/** The host retains this model and binds it outside navigation, including on logout. */
@Composable
@OptIn(ExperimentalLayoutApi::class)
internal fun BuiltInTunnels(
    model: BuiltInTunnelModel,
    binding: BuiltInTunnelBinding,
    enabled: Boolean,
    modifier: Modifier = Modifier,
) {
    val state = model.state
    val actionsEnabled = enabled && !state.busy
    val latestBinding by rememberUpdatedState(binding)
    val latestEnabled by rememberUpdatedState(enabled)
    var publishOpen by rememberSaveable(binding.accountId, binding.accountGeneration) { mutableStateOf(false) }
    var accessId by rememberSaveable(binding.accountId, binding.accountGeneration) { mutableStateOf<String?>(null) }
    var removeId by rememberSaveable(binding.accountId, binding.accountGeneration) { mutableStateOf<String?>(null) }
    LaunchedEffect(model, binding) {
        while (true) {
            delay(1_000)
            model.poll()
        }
    }

    Column(modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(vertical = 12.dp),
        verticalArrangement = Arrangement.spacedBy(16.dp)) {
        Text("Connect your services", style = MaterialTheme.typography.headlineSmall)
        Text("Share a service from this device or open a service shared with you.",
            color = MaterialTheme.colorScheme.onSurfaceVariant)
        FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            Button(onClick = { model.dismissPublicationValidationError(); publishOpen = true }, enabled = actionsEnabled) { Text("Publish service") }
            OutlinedButton(onClick = model::refresh, enabled = actionsEnabled) { Text("Refresh") }
        }
        if (state.busy) LinearProgressIndicator(Modifier.fillMaxWidth())
        state.error?.let { error ->
            TunnelError(error, onRetry = model::refresh, onDismiss = model::dismissError, enabled = actionsEnabled)
        }
        state.notice?.let { Text(it, modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite }) }
        if (!state.loaded && !state.busy && state.error == null) Text("Open Tunnels to load your services.")

        if (state.persistentForwards.isNotEmpty()) {
            Text("Local ports", style = MaterialTheme.typography.titleMedium)
            state.persistentForwards.forEach { forward ->
                key(forward.id) {
                    PersistentTunnelCard(forward, actionsEnabled) { model.closePersistent(forward) }
                }
            }
        }
        if (state.forwards.isNotEmpty()) {
            Text("Local connections", style = MaterialTheme.typography.titleMedium)
            state.forwards.forEach { forward ->
                key(forward.id) {
                    TunnelCard {
                        Text(forward.name, style = MaterialTheme.typography.titleMedium)
                        Text(when (forward.status) {
                            "open" -> "Remote admitted"
                            "requested" -> "Waiting for remote admission"
                            "rejected" -> "Remote rejected the connection"
                            "closed" -> "Connection closed"
                            else -> "Connection status unavailable"
                        }, color = MaterialTheme.colorScheme.onSurfaceVariant)
                        if (forward.status == "open") {
                            SelectionContainer { Text(forward.host + ":" + forward.port, fontFamily = FontFamily.Monospace) }
                            Text("One-use TCP address. It accepts one local connection; opening another service creates a new address.",
                                style = MaterialTheme.typography.bodySmall)
                        }
                        TextButton(onClick = { model.close(forward) }, enabled = actionsEnabled) {
                            Text(if (forward.status in setOf("closed", "rejected")) "Dismiss" else "Close connection")
                        }
                    }
                }
            }
        }

        Text("Shared with you", style = MaterialTheme.typography.titleMedium)
        if (state.loaded && state.catalog.remote.isEmpty()) {
            Text("No shared services yet. Publish a service on another linked device, or ask a group admin to share one.",
                color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
        state.catalog.remote.forEach { remote ->
            key(model, binding, remote) {
                var identityExpanded by remember { mutableStateOf(false) }
                var detailsFocused by remember { mutableStateOf(false) }
                val identityContainer = remember { BringIntoViewRequester() }
                var identityContainerSize by remember { mutableStateOf(IntSize.Zero) }
                LaunchedEffect(detailsFocused, identityExpanded, identityContainerSize) {
                    // Reveal again after expansion or wrapped actions have actually measured.
                    // Position-only scrolling and Refresh do not restart this request.
                    if (detailsFocused && identityContainerSize.width > 0 && identityContainerSize.height > 0) {
                        identityContainer.bringIntoView()
                    }
                }
                TunnelCard(Modifier.testTag("shared-service:${remote.accountId}:${remote.deviceId}:${remote.serviceId}:${remote.tunnelId}:${remote.transport}")) {
                    Text(remote.name, style = MaterialTheme.typography.titleMedium)
                    Text(remote.transport.uppercase() + " · Published", color = MaterialTheme.colorScheme.onSurfaceVariant)
                    Text("Publishing does not guarantee this device is online.", style = MaterialTheme.typography.bodySmall)
                    FlowRow(horizontalArrangement = Arrangement.spacedBy(16.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                        Text("Account " + tunnelIdentityPreview(remote.accountId), style = MaterialTheme.typography.bodySmall,
                            fontFamily = FontFamily.Monospace, modifier = Modifier.semantics { contentDescription = "Account " + remote.accountId })
                        Text("Device " + tunnelIdentityPreview(remote.deviceId), style = MaterialTheme.typography.bodySmall,
                            fontFamily = FontFamily.Monospace, modifier = Modifier.semantics { contentDescription = "Device " + remote.deviceId })
                    }
                    Column(Modifier.bringIntoViewRequester(identityContainer)
                        .onSizeChanged { identityContainerSize = it }) {
                        Column {
                            if (identityExpanded) {
                                SelectionContainer {
                                    Column(Modifier.padding(bottom = 8.dp)) {
                                        Text("Account " + remote.accountId, style = MaterialTheme.typography.bodySmall, fontFamily = FontFamily.Monospace)
                                        Text("Device " + remote.deviceId, style = MaterialTheme.typography.bodySmall, fontFamily = FontFamily.Monospace)
                                    }
                                }
                            }
                        }
                        FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                            if (remote.transport == "tcp") {
                                Button(onClick = { model.open(remote) }, enabled = actionsEnabled) { Text("Open TCP listener") }
                            } else if (remote.transport == "udp") {
                                Button(onClick = { model.open(remote) }, enabled = actionsEnabled) { Text("Open UDP port") }
                            }
                            // Keep the same keyboard focus node during Refresh; busy suppresses
                            // activation and advertises disabled semantics without removing focus.
                            TextButton(onClick = {
                                if (latestEnabled && latestBinding == binding && model.state === state &&
                                    !model.state.busy && remote in model.state.catalog.remote) {
                                    identityExpanded = !identityExpanded
                                }
                            }, colors = ButtonDefaults.textButtonColors(contentColor = if (actionsEnabled) MaterialTheme.colorScheme.primary
                                else MaterialTheme.colorScheme.onSurface.copy(alpha = 0.38f)), modifier = Modifier.onFocusChanged { detailsFocused = it.isFocused }.semantics {
                                contentDescription = "Identity details for " + remote.name
                                stateDescription = if (identityExpanded) "Expanded" else "Collapsed"
                                if (!actionsEnabled) disabled()
                            }) { Text(if (identityExpanded) "Hide details" else "Details") }
                        }
                    }
                }
            }
        }

        HorizontalDivider()
        Text("On this device", style = MaterialTheme.typography.titleMedium)
        Text("Your linked devices have access automatically. Sharing with a group is explicit.",
            color = MaterialTheme.colorScheme.onSurfaceVariant)
        if (state.loaded && state.catalog.local.isEmpty()) Text("No services published from this device.")
        state.catalog.local.forEach { local ->
            key(local.id) {
                TunnelCard {
                    Text(local.name, style = MaterialTheme.typography.titleMedium)
                    SelectionContainer {
                        Text(local.transport.uppercase() + " · " + local.host + ":" + local.port,
                            fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodyMedium)
                    }
                    val complete = local.allowedGroups.intersect(local.sharedGroups).size
                    val incomplete = local.allowedGroups != local.sharedGroups
                    Text(if (complete == 0) "Linked devices only" else "Shared with $complete group(s)",
                        color = MaterialTheme.colorScheme.onSurfaceVariant)
                    if (incomplete) Text("A group access update is incomplete. Open Sharing to retry or remove it.",
                        color = MaterialTheme.colorScheme.error)
                    FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        OutlinedButton(onClick = { accessId = local.id }, enabled = actionsEnabled) { Text("Sharing") }
                        TextButton(onClick = { removeId = local.id }, enabled = actionsEnabled) { Text("Stop") }
                    }
                }
            }
        }
    }

    if (publishOpen) PublishTunnelDialog(model, actionsEnabled, onDismiss = { publishOpen = false })
    state.catalog.local.firstOrNull { it.id == accessId }?.let { local ->
        AlertDialog(
            onDismissRequest = { if (!state.busy) accessId = null },
            title = { Text("Share " + local.name) },
            text = {
                Column(Modifier.heightIn(max = 400.dp).verticalScroll(rememberScrollState()),
                    verticalArrangement = Arrangement.spacedBy(12.dp)) {
                    Text("Linked devices already have access.")
                    if (state.catalog.groups.isEmpty()) Text("Create a group in People before sharing this service.")
                    state.error?.let { Text(it, color = MaterialTheme.colorScheme.error,
                        modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite }) }
                    state.catalog.groups.forEach { group ->
                        val granted = group.id in local.allowedGroups
                        val shared = group.id in local.sharedGroups
                        Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                            Text(group.name, style = MaterialTheme.typography.titleSmall)
                            Text(when {
                                granted && shared -> "Shared"
                                !granted && !shared -> "Not shared"
                                granted -> "Access granted; catalog sharing is incomplete"
                                else -> "Access removed; catalog removal is incomplete"
                            }, style = MaterialTheme.typography.bodySmall)
                            if (!group.canShare) Text("Only group admins can change sharing.", style = MaterialTheme.typography.bodySmall)
                            FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                                if (!granted || !shared) TextButton(enabled = actionsEnabled && group.canShare,
                                    onClick = { model.setGroup(local, group, true) }) { Text(if (granted != shared) "Retry sharing" else "Share") }
                                if (granted || shared) TextButton(enabled = actionsEnabled && group.canShare,
                                    onClick = { model.setGroup(local, group, false) }) { Text("Remove access") }
                            }
                        }
                    }
                }
            },
            confirmButton = { TextButton(onClick = { accessId = null }, enabled = !state.busy) { Text("Done") } },
        )
    }
    state.catalog.local.firstOrNull { it.id == removeId }?.let { local ->
        AlertDialog(
            onDismissRequest = { if (!state.busy) removeId = null },
            title = { Text("Stop " + local.name + "?") },
            text = { Text("This closes the published tunnel and removes its availability from linked devices and shared groups. The local service itself keeps running.") },
            confirmButton = {
                TextButton(onClick = { removeId = null; model.remove(local) }, enabled = actionsEnabled) { Text("Stop tunnel") }
            },
            dismissButton = { TextButton(onClick = { removeId = null }, enabled = !state.busy) { Text("Cancel") } },
        )
    }
}

@Composable
private fun PublishTunnelDialog(model: BuiltInTunnelModel, enabled: Boolean, onDismiss: () -> Unit) {
    var name by rememberSaveable { mutableStateOf("") }
    var host by rememberSaveable { mutableStateOf("127.0.0.1") }
    var port by rememberSaveable { mutableStateOf("") }
    var transport by rememberSaveable { mutableStateOf("tcp") }
    var submitted by rememberSaveable { mutableStateOf(false) }
    var submittedRevision by rememberSaveable { mutableStateOf(0L) }
    val state = model.state
    val feedback = listOfNotNull(state.publicationValidationError, state.error).distinct().joinToString("\n")
    val dismiss = { model.dismissPublicationValidationError(); onDismiss() }
    LaunchedEffect(state.busy, state.publicationRevision, submitted) {
        if (submitted && !state.busy) {
            if (state.publicationRevision > submittedRevision) dismiss()
            submitted = false
        }
    }
    AlertDialog(
        onDismissRequest = { if (!state.busy) dismiss() },
        title = { Text("Publish a service") },
        text = {
            Column(Modifier.heightIn(max = 400.dp),
                verticalArrangement = Arrangement.spacedBy(12.dp)) {
                Column(Modifier.weight(1f, fill = false).fillMaxWidth()
                    .verticalScroll(rememberScrollState()),
                    verticalArrangement = Arrangement.spacedBy(12.dp)) {
                    Text("Use the host and port of a service already running on this device. It will be published for this app session.")
                    OutlinedTextField(name, { name = it }, label = { Text("Service name") }, singleLine = true,
                        enabled = enabled, modifier = Modifier.fillMaxWidth())
                    OutlinedTextField(host, { host = it }, label = { Text("Host or IP address") }, singleLine = true,
                        enabled = enabled, modifier = Modifier.fillMaxWidth())
                    OutlinedTextField(port, { port = it; model.dismissPublicationValidationError() }, label = { Text("Port") }, singleLine = true,
                        keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number), enabled = enabled,
                        modifier = Modifier.fillMaxWidth())
                    Row {
                        FilterChip(selected = transport == "tcp", onClick = { transport = "tcp" }, label = { Text("TCP") }, enabled = enabled)
                        Spacer(Modifier.width(8.dp))
                        FilterChip(selected = transport == "udp", onClick = { transport = "udp" }, label = { Text("UDP") }, enabled = enabled)
                    }
                    Text("Only linked devices can access a new service. Use Sharing afterward to grant group access.",
                        style = MaterialTheme.typography.bodySmall)
                    if (transport == "udp") Text("Linked devices with UDP forwarding support can open a local UDP port for this service.",
                        style = MaterialTheme.typography.bodySmall)
                }
                feedback.takeIf { it.isNotEmpty() }?.let { error ->
                    key(error) {
                        Text(error, color = MaterialTheme.colorScheme.error,
                            modifier = Modifier.fillMaxWidth().heightIn(max = 96.dp)
                                .verticalScroll(rememberScrollState())
                                .semantics { liveRegion = LiveRegionMode.Polite })
                    }
                }
            }
        },
        confirmButton = {
            Button(onClick = {
                submittedRevision = state.publicationRevision
                submitted = true
                model.publish(name, host, port, transport)
            }, enabled = enabled) { Text("Publish") }
        },
        dismissButton = { TextButton(onClick = dismiss, enabled = !state.busy) { Text("Cancel") } },
    )
}

// Descriptor validation restricts both identifiers to ASCII.
private fun tunnelIdentityPreview(value: String): String =
    if (value.length <= 16) value else value.take(8) + "…" + value.takeLast(4)

@Composable
private fun TunnelCard(modifier: Modifier = Modifier, content: @Composable () -> Unit) {
    Card(modifier.fillMaxWidth(), colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow)) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) { content() }
    }
}

@Composable
@OptIn(ExperimentalLayoutApi::class)
private fun TunnelError(message: String, onRetry: () -> Unit, onDismiss: () -> Unit, enabled: Boolean) {
    Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(4.dp)) {
        Text(message, color = MaterialTheme.colorScheme.error, modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite })
        FlowRow {
            TextButton(onClick = onRetry, enabled = enabled) { Text("Retry cleanup / refresh") }
            TextButton(onClick = onDismiss) { Text("Dismiss") }
        }
    }
}
